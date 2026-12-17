using System;
using System.Collections.Generic;
using System.Threading;
using System.Threading.Tasks;
using WindowsHelper.Models;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// Owns the one meeting recording a helper process may have at a time.
    ///
    /// While a session runs it pushes a status heartbeat every second. That
    /// stream is the desktop side's liveness signal in both directions: the
    /// per-stream byte counts prove audio is reaching disk, and the heartbeat
    /// going quiet is how a crashed or wedged helper becomes visible instead of
    /// leaving the UI showing a recording that stopped minutes ago.
    /// </summary>
    internal sealed class MeetingRecordingService : IDisposable
    {
        private static readonly TimeSpan StatusInterval = TimeSpan.FromSeconds(1);

        private readonly SemaphoreSlim gate = new(1, 1);
        private readonly Action<string> log;
        private readonly Action<MeetingRecordingStatus> publishStatus;

        private MeetingRecordingSession? session;
        private Timer? statusTimer;
        private bool disposed;

        internal MeetingRecordingService(
            Action<MeetingRecordingStatus> publishStatus,
            Action<string> log)
        {
            this.publishStatus = publishStatus;
            this.log = log;
        }

        internal bool IsRecording => session != null;

        internal async Task<StartMeetingRecordingResult> StartAsync(
            StartMeetingRecordingParams parameters)
        {
            await gate.WaitAsync().ConfigureAwait(false);
            try
            {
                if (disposed)
                {
                    return Failure(parameters.SessionId, "The helper is shutting down.");
                }

                if (session != null)
                {
                    // Refuse rather than silently swapping: the caller believes
                    // it owns a session id, and quietly retargeting would leave
                    // the previous folder half-written with no one to stop it.
                    return Failure(
                        parameters.SessionId,
                        $"A meeting recording is already running (session {session.SessionId}). " +
                        "Stop it before starting another.");
                }

                if (string.IsNullOrWhiteSpace(parameters.SessionId))
                {
                    return Failure(parameters.SessionId, "sessionId is required.");
                }

                if (string.IsNullOrWhiteSpace(parameters.OutputDirectory))
                {
                    return Failure(parameters.SessionId, "outputDirectory is required.");
                }

                var starting = new MeetingRecordingSession(parameters, log);
                try
                {
                    // Blocking device work off the RPC dispatch thread: opening
                    // WASAPI endpoints can take a moment on a cold audio stack.
                    await Task.Run(starting.Start).ConfigureAwait(false);
                }
                catch (Exception ex)
                {
                    log($"Meeting recording failed to start: {ex}");
                    SafeDispose(starting);
                    return new StartMeetingRecordingResult
                    {
                        Success = false,
                        SessionId = parameters.SessionId,
                        Message = ex.Message,
                        OutputDirectory = parameters.OutputDirectory,
                        Issues = ToIssueList(starting.Issues),
                    };
                }

                session = starting;
                StartStatusTimer();

                var status = starting.Snapshot(MeetingRecordingState.Recording);
                log($"Meeting recording started (session {starting.SessionId}) -> {starting.OutputDirectory}");
                PublishSafely(status);

                return new StartMeetingRecordingResult
                {
                    Success = true,
                    SessionId = starting.SessionId,
                    OutputDirectory = starting.OutputDirectory,
                    MetadataFile = starting.MetadataFile,
                    Mic = status.Mic,
                    System = status.System,
                    Issues = status.Issues,
                    Message = DescribeStartOutcome(status),
                };
            }
            finally
            {
                gate.Release();
            }
        }

        internal async Task<StopMeetingRecordingResult> StopAsync(
            StopMeetingRecordingParams parameters)
        {
            await gate.WaitAsync().ConfigureAwait(false);
            try
            {
                var current = session;
                if (current == null)
                {
                    return new StopMeetingRecordingResult
                    {
                        Success = false,
                        SessionId = parameters.SessionId,
                        Message = "No meeting recording is running.",
                    };
                }

                if (!string.IsNullOrWhiteSpace(parameters.SessionId)
                    && !string.Equals(parameters.SessionId, current.SessionId, StringComparison.Ordinal))
                {
                    return new StopMeetingRecordingResult
                    {
                        Success = false,
                        SessionId = parameters.SessionId,
                        Message = $"Session mismatch: the helper is recording {current.SessionId}.",
                    };
                }

                StopStatusTimer();
                PublishSafely(current.Snapshot(MeetingRecordingState.Stopping));

                await Task.Run(current.Stop).ConfigureAwait(false);
                session = null;

                var status = current.Snapshot(MeetingRecordingState.Stopped);
                var issues = status.Issues;
                var clean = issues == null || issues.Count == 0;
                log($"Meeting recording stopped (session {current.SessionId}); " +
                    $"mic {status.Mic.DurationMs}ms, system {status.System.DurationMs}ms" +
                    (clean ? string.Empty : $", {issues!.Count} issue(s)"));

                PublishSafely(status);
                current.Dispose();

                return new StopMeetingRecordingResult
                {
                    Success = clean,
                    SessionId = current.SessionId,
                    OutputDirectory = current.OutputDirectory,
                    MetadataFile = current.MetadataFile,
                    DurationMs = status.ElapsedMs,
                    Mic = status.Mic,
                    System = status.System,
                    Issues = issues,
                    Message = clean ? "Recording saved." : DescribeIssues(issues!),
                };
            }
            finally
            {
                gate.Release();
            }
        }

        /// <summary>
        /// Every active endpoint, flagged with the Windows roles pointing at
        /// it. Static because it needs no session — the desktop side asks
        /// before a recording exists, to populate its device picker.
        /// </summary>
        internal static ListAudioDevicesResult ListAudioDevices()
        {
            using var enumerator = new NAudio.CoreAudioApi.MMDeviceEnumerator();
            return new ListAudioDevicesResult
            {
                Inputs = AudioDeviceResolver.Describe(
                    enumerator, NAudio.CoreAudioApi.DataFlow.Capture),
                Outputs = AudioDeviceResolver.Describe(
                    enumerator, NAudio.CoreAudioApi.DataFlow.Render),
            };
        }

        internal GetMeetingRecordingStatusResult GetStatus()
        {
            var current = session;
            if (current == null)
            {
                return new GetMeetingRecordingStatusResult
                {
                    Status = new MeetingRecordingStatus
                    {
                        State = MeetingRecordingState.Idle,
                        ElapsedMs = 0,
                    },
                };
            }

            return new GetMeetingRecordingStatusResult
            {
                Status = current.Snapshot(CurrentState(current)),
            };
        }

        public void Dispose()
        {
            if (disposed) return;
            disposed = true;

            StopStatusTimer();

            var current = session;
            session = null;
            if (current != null)
            {
                // Process teardown: finalize what we have rather than leaving the
                // last header patch to the periodic checkpoint.
                log("Helper shutting down with a meeting recording active; finalizing files");
                SafeDispose(current);
            }

            gate.Dispose();
        }

        private static string CurrentState(MeetingRecordingSession current) =>
            current.AnyStreamActive
                ? MeetingRecordingState.Recording
                : MeetingRecordingState.Failed;

        private void StartStatusTimer()
        {
            statusTimer = new Timer(
                _ => EmitHeartbeat(),
                null,
                StatusInterval,
                StatusInterval);
        }

        private void StopStatusTimer()
        {
            var timer = statusTimer;
            statusTimer = null;
            timer?.Dispose();
        }

        private void EmitHeartbeat()
        {
            var current = session;
            if (current == null) return;

            try
            {
                PublishSafely(current.Snapshot(CurrentState(current)));
            }
            catch (Exception ex)
            {
                log($"Failed to publish meeting recording status: {ex.Message}");
            }
        }

        private void PublishSafely(MeetingRecordingStatus status)
        {
            try
            {
                publishStatus(status);
            }
            catch (Exception ex)
            {
                log($"Status publish threw: {ex.Message}");
            }
        }

        private void SafeDispose(MeetingRecordingSession target)
        {
            try
            {
                target.Dispose();
            }
            catch (Exception ex)
            {
                log($"Session dispose threw: {ex.Message}");
            }
        }

        private static StartMeetingRecordingResult Failure(string? sessionId, string message) =>
            new()
            {
                Success = false,
                SessionId = sessionId ?? string.Empty,
                Message = message,
            };

        private static List<MeetingRecordingIssue>? ToIssueList(
            IReadOnlyList<MeetingRecordingIssue> source) =>
            source.Count == 0 ? null : new List<MeetingRecordingIssue>(source);

        private static string DescribeStartOutcome(MeetingRecordingStatus status)
        {
            if (status.Mic.Active && status.System.Active) return "Recording microphone and system audio.";
            if (status.Mic.Active) return "Recording the microphone only; system audio is unavailable.";
            if (status.System.Active) return "Recording system audio only; the microphone is unavailable.";
            return "Recording started, but no stream is capturing.";
        }

        private static string DescribeIssues(List<MeetingRecordingIssue> issues) =>
            string.Join(
                "; ",
                issues.ConvertAll(issue =>
                    string.IsNullOrEmpty(issue.Stream)
                        ? issue.Message
                        : $"[{issue.Stream}] {issue.Message}"));
    }
}
