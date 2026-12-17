using System;
using System.IO;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// Incremental 16-bit PCM WAV writer built for hour-long sessions.
    ///
    /// The 44-byte canonical header is written up front with zero sizes, then
    /// patched in place every <see cref="HeaderPatchInterval"/> of audio. That
    /// is the whole crash story: a helper that is terminated mid-session (the
    /// desktop side kills the process on quit) leaves a file whose RIFF and
    /// data lengths already cover everything but the last few seconds, so it
    /// opens and plays as an ordinary WAV with no repair pass.
    ///
    /// Nothing is buffered in managed memory beyond one FileStream buffer —
    /// samples are converted and handed to the OS as they arrive.
    /// </summary>
    internal sealed class StreamingWavWriter : IDisposable
    {
        private const int HeaderBytes = 44;
        private const int BytesPerSample = 2;
        private static readonly TimeSpan HeaderPatchInterval = TimeSpan.FromSeconds(5);

        private readonly FileStream stream;
        private readonly byte[] convertBuffer;
        private readonly object gate = new();

        private long dataBytes;
        private long lastPatchedDataBytes;
        private DateTime lastPatchUtc;
        private bool finalized;
        private bool disposed;

        internal StreamingWavWriter(string filePath, int sampleRate, int channels)
        {
            if (sampleRate <= 0) throw new ArgumentOutOfRangeException(nameof(sampleRate));
            if (channels <= 0) throw new ArgumentOutOfRangeException(nameof(channels));

            FilePath = filePath;
            SampleRate = sampleRate;
            Channels = channels;

            var directory = Path.GetDirectoryName(filePath);
            if (!string.IsNullOrEmpty(directory))
            {
                Directory.CreateDirectory(directory);
            }

            // FileShare.Read so the file can be inspected (or copied) while the
            // session is still running.
            stream = new FileStream(
                filePath,
                FileMode.Create,
                FileAccess.Write,
                FileShare.Read,
                bufferSize: 64 * 1024,
                useAsync: false);

            convertBuffer = new byte[8192 * BytesPerSample];
            WriteHeader();
            lastPatchUtc = DateTime.UtcNow;
        }

        internal string FilePath { get; }
        internal int SampleRate { get; }
        internal int Channels { get; }

        internal long DataBytes
        {
            get { lock (gate) return dataBytes; }
        }

        /// <summary>Frames on disk (a frame is one sample across all channels).</summary>
        internal long FrameCount => DataBytes / (BytesPerSample * Channels);

        internal long DurationMs => FrameCount * 1000L / SampleRate;

        /// <summary>
        /// Append <paramref name="count"/> float samples from
        /// <paramref name="samples"/>, clamped to [-1, 1] and converted to
        /// 16-bit PCM.
        /// </summary>
        internal void WriteSamples(float[] samples, int count)
        {
            if (count <= 0) return;

            lock (gate)
            {
                ThrowIfUnusable();

                var written = 0;
                while (written < count)
                {
                    var batch = Math.Min(count - written, convertBuffer.Length / BytesPerSample);
                    for (var i = 0; i < batch; i++)
                    {
                        var sample = samples[written + i];
                        // NaN never survives the comparisons below, so screen it
                        // out rather than letting it convert to an arbitrary short.
                        if (float.IsNaN(sample)) sample = 0f;
                        else if (sample > 1f) sample = 1f;
                        else if (sample < -1f) sample = -1f;

                        var value = (short)(sample * short.MaxValue);
                        convertBuffer[i * BytesPerSample] = (byte)(value & 0xFF);
                        convertBuffer[(i * BytesPerSample) + 1] = (byte)((value >> 8) & 0xFF);
                    }

                    stream.Write(convertBuffer, 0, batch * BytesPerSample);
                    dataBytes += batch * BytesPerSample;
                    written += batch;
                }

                PatchHeaderIfDue();
            }
        }

        /// <summary>
        /// Append <paramref name="frames"/> frames of digital silence. Used to
        /// hold a stream on the session's wall clock when the capture endpoint
        /// delivers nothing (idle WASAPI loopback) — see AudioStreamRecorder.
        /// </summary>
        internal void WriteSilence(long frames)
        {
            if (frames <= 0) return;

            lock (gate)
            {
                ThrowIfUnusable();

                var remainingBytes = frames * BytesPerSample * Channels;
                Array.Clear(convertBuffer, 0, convertBuffer.Length);
                while (remainingBytes > 0)
                {
                    var batch = (int)Math.Min(remainingBytes, convertBuffer.Length);
                    stream.Write(convertBuffer, 0, batch);
                    dataBytes += batch;
                    remainingBytes -= batch;
                }

                PatchHeaderIfDue();
            }
        }

        /// <summary>
        /// Patch the RIFF and data lengths and push the file to disk. Safe to
        /// call at any time; the write position is restored afterwards.
        /// </summary>
        internal void Checkpoint()
        {
            lock (gate)
            {
                if (disposed || finalized) return;
                PatchHeader(flushToDisk: true);
            }
        }

        /// <summary>
        /// Final patch and close. Idempotent — the stop path and Dispose both
        /// call it, and an aborted session still gets a valid file.
        /// </summary>
        internal void Finish()
        {
            lock (gate)
            {
                if (finalized) return;
                finalized = true;

                try
                {
                    if (!disposed)
                    {
                        PatchHeader(flushToDisk: true);
                    }
                }
                finally
                {
                    disposed = true;
                    stream.Dispose();
                }
            }
        }

        public void Dispose() => Finish();

        private void ThrowIfUnusable()
        {
            if (disposed || finalized)
            {
                throw new ObjectDisposedException(nameof(StreamingWavWriter));
            }
        }

        private void PatchHeaderIfDue()
        {
            if (dataBytes == lastPatchedDataBytes) return;
            if (DateTime.UtcNow - lastPatchUtc < HeaderPatchInterval) return;
            PatchHeader(flushToDisk: true);
        }

        private void PatchHeader(bool flushToDisk)
        {
            var position = stream.Position;
            stream.Seek(4, SeekOrigin.Begin);
            WriteUInt32((uint)(dataBytes + HeaderBytes - 8));
            stream.Seek(40, SeekOrigin.Begin);
            WriteUInt32((uint)dataBytes);
            stream.Seek(position, SeekOrigin.Begin);
            // Flush(true) forces the OS buffers out too, which is the point:
            // a patched header that never reached the platter buys nothing.
            stream.Flush(flushToDisk);
            lastPatchedDataBytes = dataBytes;
            lastPatchUtc = DateTime.UtcNow;
        }

        private void WriteHeader()
        {
            var byteRate = SampleRate * Channels * BytesPerSample;
            var blockAlign = (short)(Channels * BytesPerSample);

            WriteAscii("RIFF");
            WriteUInt32((uint)(HeaderBytes - 8)); // patched as data grows
            WriteAscii("WAVE");
            WriteAscii("fmt ");
            WriteUInt32(16);                      // PCM fmt chunk size
            WriteUInt16(1);                       // WAVE_FORMAT_PCM
            WriteUInt16((ushort)Channels);
            WriteUInt32((uint)SampleRate);
            WriteUInt32((uint)byteRate);
            WriteUInt16((ushort)blockAlign);
            WriteUInt16(BytesPerSample * 8);      // bits per sample
            WriteAscii("data");
            WriteUInt32(0);                       // patched as data grows
        }

        private void WriteAscii(string value)
        {
            for (var i = 0; i < value.Length; i++)
            {
                stream.WriteByte((byte)value[i]);
            }
        }

        private void WriteUInt32(uint value)
        {
            stream.WriteByte((byte)(value & 0xFF));
            stream.WriteByte((byte)((value >> 8) & 0xFF));
            stream.WriteByte((byte)((value >> 16) & 0xFF));
            stream.WriteByte((byte)((value >> 24) & 0xFF));
        }

        private void WriteUInt16(ushort value)
        {
            stream.WriteByte((byte)(value & 0xFF));
            stream.WriteByte((byte)((value >> 8) & 0xFF));
        }
    }
}
