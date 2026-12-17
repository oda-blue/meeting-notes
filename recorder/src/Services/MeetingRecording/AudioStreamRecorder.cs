using System;
using System.Buffers;
using System.Collections.Concurrent;
using System.Threading;
using NAudio.Wave;
using NAudio.Wave.SampleProviders;
using WindowsHelper.Models;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// One capture endpoint, from WASAPI to a WAV file on disk.
    ///
    /// Three threads meet here, and the split is the point:
    ///
    ///   WASAPI capture thread — copies the buffer, stamps it with the session
    ///     clock, drops it in a bounded queue, returns. It never touches the
    ///     disk, so a stalled write can't make the audio engine glitch.
    ///   Writer thread — decodes, downmixes to mono, resamples, fills any gap
    ///     against the session clock, writes.
    ///   Caller thread — start/stop/snapshot.
    ///
    /// Nothing accumulates: the queue is bounded, buffers come from a pool, and
    /// audio leaves for the file as it arrives. A two-hour session costs the
    /// same memory as a two-minute one.
    /// </summary>
    internal sealed class AudioStreamRecorder : IDisposable
    {
        /// <summary>
        /// ~4 s of 10 ms WASAPI buffers. Deep enough to ride out a disk stall,
        /// shallow enough that a permanently stuck writer is noticed (as
        /// dropped chunks) rather than silently eating memory.
        /// </summary>
        private const int MaxQueuedChunks = 400;

        /// <summary>
        /// How far a stream may fall behind the session clock before the gap is
        /// filled with silence. WASAPI loopback delivers NOTHING while the
        /// render endpoint is idle, so without this a quiet stretch would
        /// shorten system.wav and slide everything after it earlier — the two
        /// files would stop describing the same moments. The threshold is well
        /// above normal scheduling jitter, so ordinary delivery never pads.
        /// </summary>
        private const long GapThresholdMs = 250;

        /// <summary>
        /// How long the writer waits for a buffer before checking the session
        /// clock itself. Gap filling used to run only when a buffer arrived,
        /// which meant an endpoint that delivered NOTHING — an idle loopback,
        /// a device whose engine never started — was never padded at all: the
        /// one case the padding exists for. The writer now keeps the file on
        /// the clock whether or not audio is arriving.
        /// </summary>
        private const int WriterIdleTickMs = 100;

        /// <summary>
        /// How long a started stream may deliver nothing before it stops being
        /// reported as receiving audio. Well past any device spin-up, and the
        /// gap filling means the file stays aligned meanwhile — this only
        /// changes what the UI is told, so it never claims a stream is capturing
        /// a call when the endpoint has gone quiet for good.
        /// </summary>
        private const long SilenceReportThresholdMs = 3000;

        /// <summary>One log line per this much filler, however many pads it took.</summary>
        private const long PadLogIntervalMs = 5000;

        /// <summary>
        /// How long a stream may be pure digital silence before it stops being
        /// reported as capturing. Long enough that a recording started before
        /// anyone speaks does not open on a warning.
        /// </summary>
        private const long SilentContentGraceMs = 5000;

        /// <summary>
        /// Below this, a sample is silence. Not exactly zero: a resampler can
        /// leave a floating-point crumb behind where the input was silent.
        /// </summary>
        private const float SilenceFloor = 1e-5f;

        private const int ReconnectDebounceMs = 300;
        private static readonly int[] ReconnectBackoffMs = { 500, 1000, 2000, 4000, 5000 };

        private readonly string kind;
        private CaptureHandle? initialHandle;
        private readonly CaptureOpener? reopen;
        private readonly string filePath;
        private readonly int targetSampleRate;
        private readonly Func<long> sessionElapsedMs;
        private readonly Action<string> log;

        private readonly BlockingCollection<CapturedChunk> queue =
            new(new ConcurrentQueue<CapturedChunk>(), MaxQueuedChunks);
        private readonly ManualResetEventSlim captureStopped = new(false);
        private readonly object stateGate = new();

        private WaveFormat sourceFormat = new(16000, 16, 1);
        private StreamingWavWriter? writer;
        private Thread? writerThread;
        private float[] readBuffer = new float[4096];

        // Reconnect supervision. The writer, the file and the session clock live
        // for the whole session; only the capture endpoint (a Binding) is swapped.
        private volatile Binding? current;
        private Thread? reconnectThread;
        private readonly ManualResetEventSlim reconnectSignal = new(false);
        private readonly ManualResetEventSlim stopEvent = new(false);
        private readonly object requestGate = new();
        private bool pendingHard;
        private string pendingReason = "";
        private volatile bool reconnecting;
        private int reconnectCount;
        private volatile string deviceName;
        private volatile string deviceId;
        private readonly int injectFailAfterMs;

        private volatile bool active;
        private volatile bool acceptingChunks;
        private volatile string? error;
        private long paddedFrames;
        private long droppedChunks;
        private long firstChunkOffsetMs = -1;
        private long lastChunkAtMs = -1;
        private long paddedMsLogged;
        private volatile bool sawAudioContent;

        internal AudioStreamRecorder(
            string kind,
            CaptureHandle handle,
            CaptureOpener? reopen,
            string filePath,
            int targetSampleRate,
            Func<long> sessionElapsedMs,
            Action<string> log)
        {
            this.kind = kind;
            this.initialHandle = handle;
            this.reopen = reopen;
            this.filePath = filePath;
            this.targetSampleRate = targetSampleRate;
            this.sessionElapsedMs = sessionElapsedMs;
            this.log = log;
            deviceName = handle.DeviceName;
            deviceId = handle.DeviceId;
            injectFailAfterMs = ParseInject(kind);
        }

        /// <summary>
        /// Test-only fault injection: MN_INJECT_FAIL="system:20,mic:30" makes every
        /// capture opened for that stream raise the device-stopped failure N seconds
        /// after it starts (the same path a real 0x88890004 takes).
        /// </summary>
        private static int ParseInject(string kind)
        {
            var spec = Environment.GetEnvironmentVariable("MN_INJECT_FAIL");
            if (string.IsNullOrWhiteSpace(spec)) return 0;
            foreach (var part in spec.Split(','))
            {
                var kv = part.Split(':');
                if (kv.Length == 2 && kv[0].Trim() == kind
                    && double.TryParse(kv[1], System.Globalization.NumberStyles.Float,
                        System.Globalization.CultureInfo.InvariantCulture, out var sec) && sec > 0)
                {
                    return (int)(sec * 1000);
                }
            }
            return 0;
        }

        internal string DeviceName => deviceName;

        internal string DeviceId => deviceId;

        internal bool Reconnecting => reconnecting;

        internal int ReconnectCount => Volatile.Read(ref reconnectCount);

        internal bool Active => active;

        internal string? Error => error;

        /// <summary>Rate actually written, which is the target unless the
        /// resampler could not be built and the stream fell back to native.</summary>
        internal int OutputSampleRate { get; private set; }

        internal int SourceSampleRate => sourceFormat.SampleRate;

        internal int SourceChannels => sourceFormat.Channels;

        internal long PaddedMs =>
            OutputSampleRate > 0
                ? Interlocked.Read(ref paddedFrames) * 1000L / OutputSampleRate
                : 0;

        internal long DroppedChunks => Interlocked.Read(ref droppedChunks);

        /// <summary>
        /// Wall-clock offset from session start to the first buffer this
        /// endpoint delivered. Recorded in metadata so the two files can be
        /// reasoned about even if a device was slow to spin up.
        /// </summary>
        internal long FirstChunkOffsetMs => Interlocked.Read(ref firstChunkOffsetMs);

        /// <summary>True once this endpoint has delivered a single buffer.</summary>
        internal bool ReceivedAnyAudio => Interlocked.Read(ref lastChunkAtMs) >= 0;

        /// <summary>True once a sample that is not digital silence has been written.</summary>
        internal bool HasAudioContent => sawAudioContent;

        /// <summary>
        /// Whether audio is actually arriving from the endpoint right now.
        ///
        /// <see cref="Active"/> answers "is the capture running", which stays
        /// true for a device that opened and then went silent forever — the
        /// file fills with padding and every byte count looks healthy. This
        /// answers the question the user is really asking of a recording
        /// indicator: is anything being captured?
        ///
        /// Buffers alone do not answer it. A muted microphone delivers buffers
        /// for as long as it is muted, and every one of them is zeros; so does
        /// a loopback whose endpoint is playing nothing. An open microphone in
        /// a silent room does not — it delivers its noise floor. Exact digital
        /// silence is therefore the tell, and the only one available.
        /// </summary>
        internal bool ReceivingAudio
        {
            get
            {
                if (!active) return false;

                var elapsed = sessionElapsedMs();
                var last = Interlocked.Read(ref lastChunkAtMs);
                var delivering = last < 0
                    ? elapsed <= SilenceReportThresholdMs
                    : elapsed - last <= SilenceReportThresholdMs;

                if (!delivering) return false;

                // The grace period covers a session that starts before anyone
                // speaks, which would otherwise open on a warning.
                return sawAudioContent || elapsed <= SilentContentGraceMs;
            }
        }

        /// <summary>
        /// Open the endpoint and begin writing. Throws if the device or file
        /// cannot be opened — the caller turns that into a reported issue for
        /// this stream rather than failing the whole session.
        /// </summary>
        internal void Start()
        {
            var handle = initialHandle!;
            initialHandle = null;

            Binding binding;
            try
            {
                binding = BuildBinding(handle, firstTime: true);
                writer = new StreamingWavWriter(filePath, OutputSampleRate, 1);
            }
            catch
            {
                handle.Dispose();
                throw;
            }

            writerThread = new Thread(WriterLoop)
            {
                IsBackground = true,
                Name = $"MeetingRecorder-{kind}",
            };

            acceptingChunks = true;
            active = true;
            writerThread.Start();

            try
            {
                current = binding;
                StartBinding(binding);
            }
            catch
            {
                current = null;
                acceptingChunks = false;
                active = false;
                queue.CompleteAdding();
                writerThread.Join(TimeSpan.FromSeconds(2));
                writer.Finish();
                DisposeBinding(binding);
                throw;
            }

            if (reopen != null)
            {
                reconnectThread = new Thread(ReconnectLoop)
                {
                    IsBackground = true,
                    Name = $"MeetingReconnect-{kind}",
                };
                reconnectThread.Start();
            }
        }

        /// <summary>Builds the decode/downmix/resample chain for one capture endpoint.</summary>
        private Binding BuildBinding(CaptureHandle handle, bool firstTime)
        {
            var format = NormalizeFormat(handle.Capture.WaveFormat);
            log($"[{kind}] Source format: {format.Encoding} {format.SampleRate}Hz " +
                $"{format.Channels}ch {format.BitsPerSample}bit");

            var source = new PushWaveProvider(format);
            ISampleProvider samples = WaveFormatSampleAdapter.ToSampleProvider(source);

            if (format.Channels > 1)
            {
                samples = new MonoDownmixSampleProvider(samples);
            }

            var outRate = format.SampleRate;
            if (targetSampleRate > 0 && targetSampleRate != format.SampleRate)
            {
                try
                {
                    samples = new WdlResamplingSampleProvider(samples, targetSampleRate);
                    outRate = targetSampleRate;
                }
                catch (Exception ex)
                {
                    // Recording at the device's own rate is a fine outcome; the
                    // file is bigger and metadata says so. Losing the session
                    // over a resampler is not.
                    log($"[{kind}] Resampler unavailable ({ex.Message}); recording at " +
                        $"{format.SampleRate}Hz");
                }
            }

            if (firstTime)
            {
                OutputSampleRate = outRate;
            }
            else if (outRate != OutputSampleRate)
            {
                // The WAV header is already fixed; a different rate cannot be appended.
                throw new InvalidOperationException(
                    $"new endpoint would write {outRate}Hz but the file is {OutputSampleRate}Hz");
            }

            sourceFormat = format;
            var binding = new Binding(handle, format, source, samples);
            binding.DataHandler = (_, e) => OnDataAvailable(binding, e);
            binding.StoppedHandler = (_, e) => OnRecordingStopped(binding, e);
            return binding;
        }

        private void StartBinding(Binding binding)
        {
            var capture = binding.Handle.Capture;
            capture.DataAvailable += binding.DataHandler;
            capture.RecordingStopped += binding.StoppedHandler;
            capture.StartRecording();

            if (injectFailAfterMs > 0)
            {
                binding.InjectTimer = new Timer(
                    _ => OnRecordingStopped(binding, new StoppedEventArgs(
                        new InvalidOperationException("injected: Stream failed - device-stopped: 0x88890004"))),
                    null, injectFailAfterMs, Timeout.Infinite);
            }
        }

        /// <summary>
        /// Releases one endpoint: stops the injection timer, unsubscribes events,
        /// stops and disposes the capture, the keep-alive and the device.
        /// Must not be called from the capture's own callback thread.
        /// </summary>
        private void DisposeBinding(Binding binding)
        {
            binding.Retired = true;
            try { binding.InjectTimer?.Dispose(); } catch { }
            binding.InjectTimer = null;
            var capture = binding.Handle.Capture;
            try
            {
                capture.DataAvailable -= binding.DataHandler;
                capture.RecordingStopped -= binding.StoppedHandler;
            }
            catch { }
            try { capture.StopRecording(); } catch { }
            binding.Handle.Dispose();
            binding.Stopped.Set();
        }

        /// <summary>
        /// Ask for the stream to be re-opened. <paramref name="hard"/> means the
        /// capture is already dead; otherwise (a device/default-change
        /// notification) the endpoint is only swapped if the resolver now picks
        /// a different one.
        /// </summary>
        internal void RequestReconnect(string reason, bool hard)
        {
            if (reopen == null || stopEvent.IsSet) return;
            lock (requestGate)
            {
                if (hard) pendingHard = true;
                pendingReason = reason;
            }
            reconnectSignal.Set();
        }

        private void ReconnectLoop()
        {
            try
            {
                while (!stopEvent.IsSet)
                {
                    reconnectSignal.Wait();
                    if (stopEvent.IsSet) break;

                    // Coalesce the burst of notifications Windows sends for one change.
                    if (stopEvent.Wait(ReconnectDebounceMs)) break;

                    bool hard;
                    string reason;
                    lock (requestGate)
                    {
                        hard = pendingHard;
                        reason = pendingReason;
                        pendingHard = false;
                        reconnectSignal.Reset();
                    }

                    try
                    {
                        DoReconnect(hard, reason);
                    }
                    catch (Exception ex)
                    {
                        log($"[{kind}] Reconnect worker error: {ex.Message}");
                        reconnecting = false;
                    }
                }
            }
            catch (ObjectDisposedException) { }
        }

        private void DoReconnect(bool hard, string reason)
        {
            var old = current;

            if (!hard)
            {
                // Soft: keep recording on the old endpoint until a different one is ready.
                var next = OpenNew(old?.Handle.DeviceId, out var unchanged);
                if (next == null)
                {
                    if (!unchanged)
                    {
                        // No endpoint to move to. If the old one is truly dead its own
                        // failure event will arrive as a hard request.
                        log($"[{kind}] Reconnect check ({reason}): no alternative endpoint");
                    }
                    return;
                }

                RecorderEvents.Raise("reconnecting", kind, reason);
                log($"[{kind}] Switching endpoint: {reason}");
                reconnecting = true;
                if (TrySwap(old, next)) return;
                // Attach failed: fall through to the retry loop (old stays live meanwhile).
            }
            else
            {
                RecorderEvents.Raise("reconnecting", kind, reason);
                log($"[{kind}] Reconnecting: {reason}");
                reconnecting = true;
                if (old != null)
                {
                    current = null;
                    DisposeBinding(old);
                }
            }

            for (var attempt = 0; !stopEvent.IsSet; attempt++)
            {
                var handle = OpenNew(null, out _);
                if (handle != null && TrySwap(current, handle)) return;

                var delay = ReconnectBackoffMs[Math.Min(attempt, ReconnectBackoffMs.Length - 1)];
                if (attempt == 0 || attempt % 5 == 4)
                {
                    log($"[{kind}] No endpoint yet (attempt {attempt + 1}); retrying in {delay}ms");
                }
                if (stopEvent.Wait(delay)) break;
            }

            reconnecting = false;
        }

        private CaptureHandle? OpenNew(string? currentId, out bool unchanged)
        {
            unchanged = false;
            try
            {
                return reopen!(currentId, out unchanged);
            }
            catch (Exception ex)
            {
                log($"[{kind}] Could not open an endpoint: {ex.Message}");
                return null;
            }
        }

        /// <summary>
        /// Attach <paramref name="handle"/> as the live capture and retire
        /// <paramref name="old"/> (if any). On failure the new handle is released
        /// and the old one is left as it was.
        /// </summary>
        private bool TrySwap(Binding? old, CaptureHandle handle)
        {
            Binding fresh;
            try
            {
                fresh = BuildBinding(handle, firstTime: false);
                current = fresh;
                StartBinding(fresh);
            }
            catch (Exception ex)
            {
                log($"[{kind}] Could not start the new endpoint '{handle.DeviceName}': {ex.Message}");
                var failed = current;
                if (failed != null && failed.Handle == handle)
                {
                    current = old;
                    DisposeBinding(failed);
                }
                else
                {
                    handle.Dispose();
                }
                return false;
            }

            if (old != null && !ReferenceEquals(old, fresh))
            {
                DisposeBinding(old);
            }

            deviceName = handle.DeviceName;
            deviceId = handle.DeviceId;
            Interlocked.Increment(ref reconnectCount);
            reconnecting = false;
            log($"[{kind}] Reconnected on '{handle.DeviceName}'");
            RecorderEvents.Raise("reconnected", kind, handle.DeviceName);
            return true;
        }

        /// <summary>
        /// Stop capturing and finalize the file. Safe to call more than once and
        /// safe to call on a stream that already failed.
        /// </summary>
        internal void Stop(TimeSpan drainTimeout)
        {
            lock (stateGate)
            {
                // Reconnect worker first: it must not open a new endpoint while
                // the file is being finalized.
                stopEvent.Set();
                reconnectSignal.Set();
                var rt = reconnectThread;
                reconnectThread = null;
                if (rt != null && !rt.Join(drainTimeout))
                {
                    log($"[{kind}] Reconnect worker did not exit within {drainTimeout.TotalMilliseconds}ms");
                }

                var binding = current;
                if (binding != null && !binding.Retired)
                {
                    binding.StopRequested = true;
                    try
                    {
                        binding.Handle.Capture.StopRecording();
                    }
                    catch (Exception ex)
                    {
                        log($"[{kind}] StopRecording threw: {ex.Message}");
                    }

                    // NAudio raises RecordingStopped once its capture thread has
                    // exited, so waiting for it is what guarantees no further
                    // DataAvailable races CompleteAdding below.
                    binding.Stopped.Wait(drainTimeout);
                }
                acceptingChunks = false;

                try
                {
                    queue.CompleteAdding();
                }
                catch (ObjectDisposedException)
                {
                    // Already torn down.
                }

                var thread = writerThread;
                writerThread = null;
                var drained = thread == null || thread.Join(drainTimeout);
                if (!drained)
                {
                    log($"[{kind}] Writer thread did not drain within " +
                        $"{drainTimeout.TotalMilliseconds}ms; finalizing with what reached disk");
                }

                active = false;

                var currentWriter = writer;
                if (currentWriter != null)
                {
                    // Padded only once the writer thread is known to be gone: a
                    // stuck writer may still be mid-write, and two threads
                    // writing one file is worse than a file that ends early.
                    if (drained)
                    {
                        try
                        {
                            // The two files describe one timeline, so they end
                            // together as well as start together: a stream that
                            // died at minute three of a one-hour call is padded
                            // out rather than left looking like a complete short
                            // file.
                            //
                            // No threshold here, unlike the live padding:
                            // nothing is in flight any more, so the file should
                            // land exactly on the session clock rather than a
                            // quarter second short.
                            PadTo(sessionElapsedMs(), currentWriter, 0);
                        }
                        catch (Exception ex)
                        {
                            log($"[{kind}] Final padding failed ({ex.Message}); " +
                                "finalizing with what reached disk");
                        }
                    }

                    currentWriter.Finish();
                }

                if (binding != null)
                {
                    current = null;
                    DisposeBinding(binding);
                }
                var unused = initialHandle;
                initialHandle = null;
                unused?.Dispose();
            }
        }

        internal MeetingRecordingStreamStatus Snapshot()
        {
            var currentWriter = writer;
            return new MeetingRecordingStreamStatus
            {
                Active = active,
                ReceivingAudio = ReceivingAudio,
                Device = DeviceName,
                SampleRate = OutputSampleRate > 0 ? OutputSampleRate : null,
                Channels = 1,
                FilePath = filePath,
                BytesWritten = currentWriter?.DataBytes ?? 0,
                DurationMs = currentWriter?.DurationMs ?? 0,
                PaddedMs = PaddedMs,
                Error = error,
                Reconnects = ReconnectCount,
                Reconnecting = reconnecting,
            };
        }

        public void Dispose()
        {
            Stop(TimeSpan.FromSeconds(3));
            queue.Dispose();
            reconnectSignal.Dispose();
            stopEvent.Dispose();
        }

        private void OnDataAvailable(Binding binding, WaveInEventArgs e)
        {
            if (!acceptingChunks || binding.Retired || e.BytesRecorded <= 0) return;

            // Stamped here, on the capture thread, so gap filling measures where
            // the audio actually sat in time — not when the writer got round to
            // it. A writer stall must not be mistaken for silence on the wire.
            var capturedAtMs = sessionElapsedMs();
            Interlocked.CompareExchange(ref firstChunkOffsetMs, capturedAtMs, -1);
            Interlocked.Exchange(ref lastChunkAtMs, capturedAtMs);

            var buffer = ArrayPool<byte>.Shared.Rent(e.BytesRecorded);
            Buffer.BlockCopy(e.Buffer, 0, buffer, 0, e.BytesRecorded);
            var chunk = new CapturedChunk(buffer, e.BytesRecorded, capturedAtMs, binding);

            try
            {
                if (!queue.TryAdd(chunk))
                {
                    ArrayPool<byte>.Shared.Return(buffer);
                    var dropped = Interlocked.Increment(ref droppedChunks);
                    if (dropped == 1 || dropped % 100 == 0)
                    {
                        log($"[{kind}] Capture queue full; dropped {dropped} buffer(s). " +
                            "The writer is not keeping up with the device.");
                    }
                }
            }
            catch (Exception ex) when (ex is InvalidOperationException or ObjectDisposedException)
            {
                // CompleteAdding (or teardown) won the race with an in-flight
                // callback. The buffer is ours to return either way.
                ArrayPool<byte>.Shared.Return(buffer);
            }
        }

        private void OnRecordingStopped(Binding binding, StoppedEventArgs e)
        {
            // Runs on the capture's own thread (or the injection timer): only
            // signal here. Disposing the capture from this thread would join itself.
            if (!binding.StopRequested && !binding.Retired && !stopEvent.IsSet)
            {
                // Unplugged device, driver reset, endpoint disabled/switched
                // (AUDCLNT_E_DEVICE_INVALIDATED). The reconnect worker re-opens
                // this stream; the file keeps its place on the session clock
                // through the idle-tick padding meanwhile.
                var msg = e.Exception?.Message ?? "capture stopped unexpectedly";
                log($"[{kind}] Stream failed — device-stopped: {msg}");
                if (reopen != null)
                {
                    RequestReconnect($"device-stopped: {msg}", hard: true);
                }
                else
                {
                    Fail("device-stopped", msg);
                }
            }

            binding.Stopped.Set();
        }

        private void WriterLoop()
        {
            try
            {
                while (true)
                {
                    // A timed take rather than a blocking enumeration: the wait
                    // expiring is itself information — nothing is arriving from
                    // this endpoint — and the file has to be held on the session
                    // clock through it.
                    if (queue.TryTake(out var chunk, WriterIdleTickMs))
                    {
                        try
                        {
                            ProcessChunk(chunk);
                        }
                        finally
                        {
                            ArrayPool<byte>.Shared.Return(chunk.Buffer);
                        }

                        continue;
                    }

                    if (queue.IsCompleted) break;

                    PadToSessionClock();
                }
            }
            catch (ObjectDisposedException)
            {
                // Torn down underneath us; whatever reached disk is finalized
                // by Stop.
            }
            catch (Exception ex)
            {
                Fail("write-failed", ex.Message);
            }
        }

        private void ProcessChunk(CapturedChunk chunk)
        {
            var currentWriter = writer;
            var binding = chunk.Binding;
            var source = binding.Source;
            var chain = binding.Pipeline;
            if (currentWriter == null) return;

            try
            {
                FillGapBefore(chunk, currentWriter);

                source.Push(chunk.Buffer, chunk.Count);
                while (source.Available > 0)
                {
                    var read = chain.Read(readBuffer, 0, readBuffer.Length);
                    if (read <= 0)
                    {
                        // Not enough input left to produce an output sample; the
                        // remainder stays queued for the next chunk.
                        break;
                    }

                    NoteAudioContent(read);
                    currentWriter.WriteSamples(readBuffer, read);
                }
            }
            catch (Exception ex)
            {
                // Disk full, file handle lost, device format nonsense. Report it
                // and stop consuming — what already reached disk stays playable.
                Fail("write-failed", ex.Message);
                throw;
            }
        }

        /// <summary>
        /// Hold the file on the session's wall clock. The deficit is measured
        /// against where this buffer's audio STARTED, so an endpoint that simply
        /// went quiet gets its silence written rather than skipped.
        /// </summary>
        private void FillGapBefore(CapturedChunk chunk, StreamingWavWriter currentWriter)
        {
            var format = chunk.Binding.Format;
            var sourceFrames = chunk.Count / Math.Max(1, format.BlockAlign);
            var chunkMs = sourceFrames * 1000L / Math.Max(1, format.SampleRate);
            var chunkStartMs = Math.Max(0, chunk.CapturedAtMs - chunkMs);

            PadTo(chunkStartMs, currentWriter, GapThresholdMs);
        }

        /// <summary>
        /// Called from the writer's idle tick, when nothing has arrived to
        /// measure against. Padding stops one threshold short of now so audio
        /// still in flight lands where it belongs rather than behind filler.
        /// </summary>
        private void PadToSessionClock()
        {
            var currentWriter = writer;
            if (currentWriter == null) return;

            PadTo(sessionElapsedMs() - GapThresholdMs, currentWriter, GapThresholdMs);
        }

        /// <summary>
        /// Write silence until the file covers <paramref name="targetMs"/> of
        /// the session clock. A deficit under <paramref name="thresholdMs"/> is
        /// left alone so ordinary scheduling jitter never pads.
        /// </summary>
        private void PadTo(long targetMs, StreamingWavWriter currentWriter, long thresholdMs)
        {
            if (OutputSampleRate <= 0 || targetMs <= 0) return;

            var expectedFrames = targetMs * OutputSampleRate / 1000L;
            var deficitFrames = expectedFrames - currentWriter.FrameCount;
            var thresholdFrames = thresholdMs * OutputSampleRate / 1000L;
            if (deficitFrames <= thresholdFrames) return;

            currentWriter.WriteSilence(deficitFrames);
            var totalMs = Interlocked.Add(ref paddedFrames, deficitFrames)
                * 1000L / OutputSampleRate;

            // A dead endpoint pads every quarter second for the length of the
            // call, so report by the amount rather than the event.
            if (totalMs - Interlocked.Read(ref paddedMsLogged) < PadLogIntervalMs) return;

            Interlocked.Exchange(ref paddedMsLogged, totalMs);
            log($"[{kind}] {totalMs}ms of this file is silence written to hold it on the " +
                "session clock; the endpoint is delivering little or nothing");
        }

        /// <summary>
        /// Notices the first sample that is not silence. One pass over a buffer
        /// that has just been decoded and is about to be written anyway.
        /// </summary>
        private void NoteAudioContent(int sampleCount)
        {
            if (sawAudioContent) return;

            for (var index = 0; index < sampleCount; index++)
            {
                if (Math.Abs(readBuffer[index]) <= SilenceFloor) continue;

                sawAudioContent = true;
                log($"[{kind}] Audio content detected");
                return;
            }
        }

        private void Fail(string code, string message)
        {
            if (error != null) return;
            error = $"{code}: {message}";
            active = false;
            acceptingChunks = false;
            stopEvent.Set();
            reconnectSignal.Set();
            log($"[{kind}] Stream failed — {error}");

            try
            {
                queue.CompleteAdding();
            }
            catch (ObjectDisposedException)
            {
                // Already gone.
            }
        }

        /// <summary>
        /// Shared-mode WASAPI reports its mix format, which is normally
        /// WAVEFORMATEXTENSIBLE. The sample-provider converters only understand
        /// plain Pcm/IeeeFloat, so unwrap first.
        /// </summary>
        private static WaveFormat NormalizeFormat(WaveFormat format)
        {
            if (format is WaveFormatExtensible extensible)
            {
                try
                {
                    return extensible.ToStandardWaveFormat();
                }
                catch (InvalidOperationException)
                {
                    // Genuinely exotic (>2ch compressed, say). Fall through and
                    // let the converter raise a clearer error.
                }
            }

            return format;
        }

        /// <summary>One capture endpoint and the decode chain built for its format.</summary>
        private sealed class Binding
        {
            internal Binding(CaptureHandle handle, WaveFormat format, PushWaveProvider source, ISampleProvider pipeline)
            {
                Handle = handle;
                Format = format;
                Source = source;
                Pipeline = pipeline;
            }

            internal CaptureHandle Handle { get; }
            internal WaveFormat Format { get; }
            internal PushWaveProvider Source { get; }
            internal ISampleProvider Pipeline { get; }
            internal EventHandler<WaveInEventArgs> DataHandler = null!;
            internal EventHandler<StoppedEventArgs> StoppedHandler = null!;
            internal Timer? InjectTimer;
            internal volatile bool Retired;
            internal volatile bool StopRequested;
            internal ManualResetEventSlim Stopped { get; } = new(false);
        }

        private readonly struct CapturedChunk
        {
            internal CapturedChunk(byte[] buffer, int count, long capturedAtMs, Binding binding)
            {
                Buffer = buffer;
                Count = count;
                CapturedAtMs = capturedAtMs;
                Binding = binding;
            }

            internal byte[] Buffer { get; }
            internal int Count { get; }
            internal Binding Binding { get; }

            /// <summary>Session wall clock when WASAPI delivered this buffer.</summary>
            internal long CapturedAtMs { get; }
        }
    }
}
