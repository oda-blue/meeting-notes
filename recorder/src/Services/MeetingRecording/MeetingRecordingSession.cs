using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using NAudio.CoreAudioApi;
using NAudio.Wave;
using WindowsHelper.Models;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// One meeting recording: the microphone and the system's render loopback,
    /// started together, stopped together, written to one folder.
    ///
    /// Both halves are deliberately independent once running. If the microphone
    /// is unplugged mid-call, system.wav keeps going and the session reports the
    /// microphone as down — half a recording of a conversation is worth far more
    /// than none, and the status the desktop side renders says which half is
    /// live, so "recording" never means more than it should.
    /// </summary>
    internal sealed class MeetingRecordingSession : IDisposable
    {
        internal const string MicFileName = "mic.wav";
        internal const string SystemFileName = "system.wav";

        private static readonly TimeSpan DrainTimeout = TimeSpan.FromSeconds(5);

        /// <summary>
        /// How often the session asks Windows where audio is playing. The survey walks
        /// every render endpoint's audio sessions through COM, which costs about 90 ms of
        /// CPU a round on this PC (~9% of a core at 1 s); it is advisory only, so 5 s.
        /// </summary>
        private static readonly TimeSpan AudioSurveyInterval = TimeSpan.FromSeconds(5);

        /// <summary>
        /// Consecutive surveys before reporting audio on an endpoint that is
        /// not being recorded. A notification sound from another app would
        /// otherwise flash a warning about a device nobody is calling on.
        /// </summary>
        private const int AudioElsewhereConfirmations = 2;

        private readonly Action<string> log;
        private readonly Stopwatch clock = Stopwatch.StartNew();
        private readonly List<MeetingRecordingIssue> issues = new();
        private readonly object gate = new();

        private MMDeviceEnumerator? enumerator;
        private AudioStreamRecorder? micRecorder;
        private AudioStreamRecorder? systemRecorder;
        private DeviceChangeWatcher? watcher;
        private SessionMetadata metadata = new();
        private DateTimeOffset startedAt;
        private long? finalDurationMs;
        private bool stopped;
        private string? systemDeviceId;
        private readonly Stopwatch audioSurveyClock = Stopwatch.StartNew();
        private string? audioElsewhere;
        private string? audioElsewhereCandidate;
        private int audioElsewhereStreak;

        internal MeetingRecordingSession(StartMeetingRecordingParams parameters, Action<string> log)
        {
            this.log = log;
            SessionId = parameters.SessionId;
            OutputDirectory = parameters.OutputDirectory;
            Parameters = parameters;
        }

        internal string SessionId { get; }
        internal string OutputDirectory { get; }
        internal StartMeetingRecordingParams Parameters { get; }
        internal string? MetadataFile { get; private set; }

        internal long ElapsedMs => finalDurationMs ?? clock.ElapsedMilliseconds;

        /// <summary>True while at least one stream is still capturing.</summary>
        internal bool AnyStreamActive =>
            (micRecorder?.Active ?? false) || (systemRecorder?.Active ?? false);

        /// <summary>
        /// Open both endpoints. Throws only when NOTHING could be opened —
        /// a single failed stream is recorded as an issue and the session runs
        /// on the other one.
        /// </summary>
        internal void Start()
        {
            Directory.CreateDirectory(OutputDirectory);

            startedAt = ParseStartedAt(Parameters.StartedAt);
            var targetSampleRate = (int)(Parameters.TargetSampleRate ?? 16000);
            var captureSystemAudio = Parameters.CaptureSystemAudio ?? true;

            enumerator = new MMDeviceEnumerator();
            // Reset the clock as late as possible: it is the origin both files
            // are padded against, so it must start when capture does, not when
            // the RPC arrived.
            clock.Restart();

            StartMicrophone(targetSampleRate);

            if (captureSystemAudio)
            {
                StartSystemAudio(targetSampleRate);
            }
            else
            {
                log("System audio capture disabled for this session");
            }

            if (micRecorder == null && systemRecorder == null)
            {
                throw new InvalidOperationException(
                    "Neither the microphone nor system audio could be opened. " +
                    DescribeIssues());
            }

            try
            {
                // Lets a changed default device move the stream BEFORE the old
                // endpoint is invalidated (0x88890004).
                watcher = new DeviceChangeWatcher(
                    (flow, reason, deviceId) => OnDeviceEvent(flow, reason, deviceId));
                enumerator.RegisterEndpointNotificationCallback(watcher);
            }
            catch (Exception ex)
            {
                watcher = null;
                log($"Device change notifications unavailable ({ex.Message}); relying on failure detection");
            }

            metadata = BuildMetadata();
            MetadataFile = SessionMetadataWriter.Write(OutputDirectory, metadata);
        }

        internal void Stop()
        {
            lock (gate)
            {
                if (stopped) return;
                stopped = true;

                finalDurationMs = clock.ElapsedMilliseconds;
                clock.Stop();

                // Notifications first: no device event may start a reconnect now.
                try
                {
                    if (watcher != null) enumerator?.UnregisterEndpointNotificationCallback(watcher);
                }
                catch (Exception ex)
                {
                    log($"Unregister device notifications threw: {ex.Message}");
                }
                watcher = null;

                // The loopback keep-alive is released with its capture (CaptureHandle).
                StopStream(micRecorder, MeetingRecordingStreamKind.Mic);
                StopStream(systemRecorder, MeetingRecordingStreamKind.System);

                enumerator?.Dispose();
                enumerator = null;

                try
                {
                    metadata = BuildMetadata();
                    MetadataFile = SessionMetadataWriter.Write(OutputDirectory, metadata);
                }
                catch (Exception ex)
                {
                    // The audio is the deliverable; metadata is the label on it.
                    AddIssue(MeetingRecordingStreamKind.Session, "metadata-write-failed", ex.Message);
                    log($"Failed to write metadata.json: {ex.Message}");
                }
            }
        }

        internal MeetingRecordingStatus Snapshot(string state)
        {
            lock (gate)
            {
                RefreshAudioElsewhere();
                return new MeetingRecordingStatus
                {
                    UnrecordedAudioDevice = audioElsewhere,
                    SessionId = SessionId,
                    State = state,
                    ElapsedMs = ElapsedMs,
                    OutputDirectory = OutputDirectory,
                    Mic = micRecorder?.Snapshot() ?? MissingStream(MicFileName),
                    System = systemRecorder?.Snapshot() ?? MissingStream(SystemFileName),
                    Issues = issues.Count > 0 ? new List<MeetingRecordingIssue>(issues) : null,
                };
            }
        }

        internal IReadOnlyList<MeetingRecordingIssue> Issues
        {
            get { lock (gate) return new List<MeetingRecordingIssue>(issues); }
        }

        public void Dispose()
        {
            Stop();
            micRecorder?.Dispose();
            systemRecorder?.Dispose();
        }

        /// <summary>
        /// Notices audio coming out of an endpoint this session is not
        /// recording — a call app pointed at a headset while the recorder
        /// follows a role that names a monitor, say. Reported while the call is
        /// still happening, which is the only time it can still be fixed.
        /// </summary>
        private void RefreshAudioElsewhere()
        {
            if (stopped || enumerator == null) return;
            if (audioSurveyClock.Elapsed < AudioSurveyInterval) return;
            audioSurveyClock.Restart();

            try
            {
                var elsewhere = AudioActivityPolicy.AudioElsewhere(
                    AudioSessionScout.Survey(enumerator, log),
                    systemDeviceId);

                if (elsewhere == null)
                {
                    audioElsewhereCandidate = null;
                    audioElsewhereStreak = 0;
                    audioElsewhere = null;
                    return;
                }

                if (elsewhere.DeviceName == audioElsewhereCandidate)
                {
                    audioElsewhereStreak++;
                }
                else
                {
                    audioElsewhereCandidate = elsewhere.DeviceName;
                    audioElsewhereStreak = 1;
                }

                if (audioElsewhereStreak < AudioElsewhereConfirmations) return;
                if (audioElsewhere == elsewhere.DeviceName) return;

                audioElsewhere = elsewhere.DeviceName;
                AddIssue(
                    MeetingRecordingStreamKind.System,
                    "audio-elsewhere",
                    $"Audio is playing on '{elsewhere.DeviceName}' " +
                    $"({string.Join(", ", elsewhere.Processes)}), which this session is not recording.");
                log($"Audio is playing on '{elsewhere.DeviceName}', which is not being recorded");
            }
            catch (Exception ex)
            {
                // Advisory only. A survey that throws must not disturb a
                // recording that is going fine.
                log($"Could not survey audio endpoints: {ex.Message}");
            }
        }

        private void StartMicrophone(int targetSampleRate)
        {
            MMDevice? device = null;
            try
            {
                device = AudioDeviceResolver.ResolveMicrophone(
                    enumerator!,
                    Parameters.MicrophoneNames,
                    log);
                if (AudioDeviceResolver.LastFallbackWarning is { } micWarn)
                    AddIssue(MeetingRecordingStreamKind.Mic, "device-fallback", micWarn);

                if (device == null)
                {
                    AddIssue(
                        MeetingRecordingStreamKind.Mic,
                        "no-microphone",
                        "No active microphone endpoint is available on this machine.");
                    return;
                }

                var handle = new CaptureHandle(new WasapiCapture(device), device, null, log);
                device = null; // owned by the handle now
                var recorder = new AudioStreamRecorder(
                    MeetingRecordingStreamKind.Mic,
                    handle,
                    OpenMicrophone,
                    Path.Combine(OutputDirectory, MicFileName),
                    targetSampleRate,
                    () => clock.ElapsedMilliseconds,
                    log);

                recorder.Start();
                micRecorder = recorder;
                log($"Microphone recording started on '{handle.DeviceName}'");
            }
            catch (Exception ex)
            {
                AddIssue(MeetingRecordingStreamKind.Mic, "microphone-init-failed", ex.Message);
                log($"Microphone capture failed to start: {ex}");
                device?.Dispose();
            }
        }

        private void StartSystemAudio(int targetSampleRate)
        {
            MMDevice? device = null;
            try
            {
                device = AudioDeviceResolver.ResolveSystemOutput(
                    enumerator!,
                    Parameters.SystemAudioDeviceNames,
                    log);
                if (AudioDeviceResolver.LastFallbackWarning is { } sysWarn)
                    AddIssue(MeetingRecordingStreamKind.System, "device-fallback", sysWarn);
                if (device == null)
                {
                    AddIssue(
                        MeetingRecordingStreamKind.System,
                        "no-output-device",
                        "No active audio output endpoint is available, so there is nothing to record.");
                    return;
                }

                // Started before the capture so the engine is already running
                // when the first loopback buffer is expected.
                var handle = BuildSystemHandle(device);
                device = null; // owned by the handle now
                var recorder = new AudioStreamRecorder(
                    MeetingRecordingStreamKind.System,
                    handle,
                    OpenSystemOutput,
                    Path.Combine(OutputDirectory, SystemFileName),
                    targetSampleRate,
                    () => clock.ElapsedMilliseconds,
                    log);

                systemDeviceId = handle.DeviceId;
                recorder.Start();
                systemRecorder = recorder;
                log($"System audio (loopback) recording started on '{handle.DeviceName}'");
            }
            catch (Exception ex)
            {
                AddIssue(MeetingRecordingStreamKind.System, "loopback-init-failed", ex.Message);
                log($"System audio capture failed to start: {ex}");
                device?.Dispose();
            }
        }

        /// <summary>Loopback capture on <paramref name="device"/>, with a keep-alive on the same endpoint.</summary>
        private CaptureHandle BuildSystemHandle(MMDevice device)
        {
            var keepAlive = new LoopbackKeepAlive(log);
            keepAlive.TryStart(enumerator!, device);
            try
            {
                return new CaptureHandle(new WasapiLoopbackCapture(device), device, keepAlive, log);
            }
            catch
            {
                keepAlive.Dispose();
                throw;
            }
        }

        private CaptureHandle? OpenMicrophone(string? currentDeviceId, out bool unchanged)
        {
            unchanged = false;
            var en = enumerator;
            if (en == null || stopped) return null;

            var device = AudioDeviceResolver.ResolveMicrophone(en, Parameters.MicrophoneNames, log);
            if (device == null) return null;
            if (currentDeviceId != null && device.ID == currentDeviceId)
            {
                device.Dispose();
                unchanged = true;
                return null;
            }

            try
            {
                return new CaptureHandle(new WasapiCapture(device), device, null, log);
            }
            catch
            {
                device.Dispose();
                throw;
            }
        }

        private CaptureHandle? OpenSystemOutput(string? currentDeviceId, out bool unchanged)
        {
            unchanged = false;
            var en = enumerator;
            if (en == null || stopped) return null;
            if (InjectedNoDevice()) return null;

            // Same selection as at start: follows the endpoint that is actually playing.
            var device = AudioDeviceResolver.ResolveSystemOutput(en, Parameters.SystemAudioDeviceNames, log);
            if (device == null) return null;
            if (currentDeviceId != null && device.ID == currentDeviceId)
            {
                device.Dispose();
                unchanged = true;
                return null;
            }

            try
            {
                var handle = BuildSystemHandle(device);
                systemDeviceId = handle.DeviceId;
                return handle;
            }
            catch
            {
                device.Dispose();
                throw;
            }
        }

        /// <summary>
        /// Test-only: MN_INJECT_NODEVICE="from:to" (session seconds) makes the
        /// system output look absent to reopen attempts in that window.
        /// </summary>
        private bool InjectedNoDevice()
        {
            var spec = Environment.GetEnvironmentVariable("MN_INJECT_NODEVICE");
            if (string.IsNullOrWhiteSpace(spec)) return false;
            var parts = spec.Split(':');
            if (parts.Length != 2
                || !double.TryParse(parts[0], System.Globalization.NumberStyles.Float, System.Globalization.CultureInfo.InvariantCulture, out var from)
                || !double.TryParse(parts[1], System.Globalization.NumberStyles.Float, System.Globalization.CultureInfo.InvariantCulture, out var to))
                return false;
            var now = clock.ElapsedMilliseconds / 1000.0;
            return now >= from && now < to;
        }

        private void OnDeviceEvent(DataFlow flow, string reason, string? deviceId)
        {
            // COM notification thread: only signal.
            if (stopped) return;
            var recorder = flow == DataFlow.Render ? systemRecorder : micRecorder;
            if (recorder == null) return;
            if (deviceId != null && reason != "default-changed" && deviceId != recorder.DeviceId) return;
            recorder.RequestReconnect(reason, hard: false);
        }

        private void StopStream(AudioStreamRecorder? recorder, string kind)
        {
            if (recorder == null) return;

            try
            {
                recorder.Stop(DrainTimeout);
            }
            catch (Exception ex)
            {
                AddIssue(kind, "stop-failed", ex.Message);
                log($"[{kind}] Stop threw: {ex}");
            }

            if (recorder.Error != null)
            {
                AddIssue(kind, "stream-error", recorder.Error);
            }

            if (recorder.ReconnectCount > 0)
            {
                log($"[{kind}] {recorder.ReconnectCount} reconnect(s) during this session");
            }

            if (recorder.ReceivedAnyAudio && !recorder.HasAudioContent)
            {
                // Buffers arrived and every one of them was zeros: a muted
                // microphone, or an endpoint playing nothing for the whole
                // session. The file is the right length and holds nothing.
                AddIssue(
                    kind,
                    "silent-audio",
                    $"'{recorder.DeviceName}' delivered only silence, so {kind}.wav has no audio in it. " +
                    "Check that the device is not muted.");
            }

            if (!recorder.ReceivedAnyAudio)
            {
                // The file is on the session clock and entirely silence. Said
                // plainly here because the alternative is a folder of
                // convincing-looking WAVs that turn out to hold nothing.
                AddIssue(
                    kind,
                    "no-audio-received",
                    $"'{recorder.DeviceName}' never delivered any audio, so {kind}.wav is silence. " +
                    "Check that the endpoint is the one the call is using.");
            }

            if (recorder.DroppedChunks > 0)
            {
                AddIssue(
                    kind,
                    "dropped-buffers",
                    $"{recorder.DroppedChunks} capture buffer(s) were dropped; " +
                    "that audio is missing from the file.");
            }
        }

        private SessionMetadata BuildMetadata()
        {
            var result = new SessionMetadata
            {
                SessionId = SessionId,
                App = new SessionMetadata.AppInfo { Version = Parameters.AppVersion },
                StartedAt = SessionMetadataWriter.Iso(startedAt),
                StartedAtLocal = SessionMetadataWriter.IsoLocal(startedAt),
                StoppedAt = finalDurationMs.HasValue
                    ? SessionMetadataWriter.Iso(startedAt.AddMilliseconds(finalDurationMs.Value))
                    : null,
                DurationMs = finalDurationMs,
            };

            if (micRecorder != null)
            {
                result.Streams["mic"] = DescribeStream(micRecorder, MicFileName, "microphone");
            }

            if (systemRecorder != null)
            {
                result.Streams["system"] =
                    DescribeStream(systemRecorder, SystemFileName, "wasapi-loopback");
            }

            return result;
        }

        private SessionMetadata.StreamInfo DescribeStream(
            AudioStreamRecorder recorder,
            string fileName,
            string captureMode)
        {
            var snapshot = recorder.Snapshot();
            return new SessionMetadata.StreamInfo
            {
                File = fileName,
                CaptureMode = captureMode,
                Device = recorder.DeviceName,
                SourceSampleRate = recorder.SourceSampleRate,
                SourceChannels = recorder.SourceChannels,
                SampleRate = recorder.OutputSampleRate,
                Channels = 1,
                StartOffsetMs = recorder.FirstChunkOffsetMs >= 0
                    ? recorder.FirstChunkOffsetMs
                    : null,
                DurationMs = finalDurationMs.HasValue ? snapshot.DurationMs : null,
                PaddedMs = recorder.PaddedMs,
                // Padding excluded, or this would always read ~0: the file is
                // held on the session clock, so the only honest measure of what
                // the device produced is the audio it actually delivered. A
                // stream that captured nothing reports the whole session as its
                // deficit, which is the tell worth having.
                DriftMs = finalDurationMs.HasValue
                    ? snapshot.DurationMs - recorder.PaddedMs - finalDurationMs.Value
                    : null,
                DroppedBuffers = recorder.DroppedChunks,
                Error = recorder.Error ?? (recorder.ReceivedAnyAudio
                    ? null
                    : "no-audio-received: the endpoint delivered no buffers; this file is silence"),
            };
        }

        private static MeetingRecordingStreamStatus MissingStream(string fileName) =>
            new()
            {
                Active = false,
                ReceivingAudio = false,
                FilePath = null,
                BytesWritten = 0,
                DurationMs = 0,
                PaddedMs = 0,
            };

        private void AddIssue(string stream, string code, string message)
        {
            lock (gate)
            {
                issues.Add(new MeetingRecordingIssue
                {
                    Stream = stream,
                    Code = code,
                    Message = message,
                });
            }
        }

        private string DescribeIssues()
        {
            lock (gate)
            {
                if (issues.Count == 0) return string.Empty;
                return string.Join("; ", issues.ConvertAll(issue => $"{issue.Code}: {issue.Message}"));
            }
        }

        private static DateTimeOffset ParseStartedAt(string? value)
        {
            if (!string.IsNullOrWhiteSpace(value)
                && DateTimeOffset.TryParse(
                    value,
                    System.Globalization.CultureInfo.InvariantCulture,
                    System.Globalization.DateTimeStyles.RoundtripKind,
                    out var parsed))
            {
                return parsed;
            }

            return DateTimeOffset.UtcNow;
        }
    }
}
