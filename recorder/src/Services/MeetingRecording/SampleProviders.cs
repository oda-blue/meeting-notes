using System;
using System.Collections.Generic;
using NAudio.Wave;
using NAudio.Wave.SampleProviders;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// The push half of the capture pipeline: WASAPI hands us buffers, NAudio's
    /// sample providers want to pull. This sits between them as a plain byte
    /// queue in the capture's own format.
    ///
    /// NOT thread-safe by design. Only the stream's writer thread touches it —
    /// the capture thread hands buffers over through the recorder's bounded
    /// queue first, so a slow disk can never block WASAPI.
    /// </summary>
    internal sealed class PushWaveProvider : IWaveProvider
    {
        private readonly Queue<PendingBuffer> pending = new();
        private int headOffset;
        private long available;

        internal PushWaveProvider(WaveFormat waveFormat)
        {
            WaveFormat = waveFormat;
        }

        public WaveFormat WaveFormat { get; }

        /// <summary>Bytes queued but not yet pulled.</summary>
        internal long Available => available;

        internal void Push(byte[] buffer, int count)
        {
            if (count <= 0) return;
            var copy = new byte[count];
            Buffer.BlockCopy(buffer, 0, copy, 0, count);
            pending.Enqueue(new PendingBuffer(copy, count));
            available += count;
        }

        public int Read(byte[] buffer, int offset, int count)
        {
            // Always hand back whole frames. Downstream providers assume a read
            // is frame-aligned; a split frame would swap the channel order for
            // the rest of the session.
            var blockAlign = WaveFormat.BlockAlign;
            var limit = Math.Min(count - (count % blockAlign), (int)Math.Min(available, int.MaxValue));
            limit -= limit % blockAlign;
            if (limit <= 0) return 0;

            var written = 0;
            while (written < limit && pending.Count > 0)
            {
                var head = pending.Peek();
                var remaining = head.Count - headOffset;
                var take = Math.Min(remaining, limit - written);
                Buffer.BlockCopy(head.Data, headOffset, buffer, offset + written, take);
                written += take;
                headOffset += take;

                if (headOffset >= head.Count)
                {
                    pending.Dequeue();
                    headOffset = 0;
                }
            }

            available -= written;
            return written;
        }

        private readonly struct PendingBuffer
        {
            internal PendingBuffer(byte[] data, int count)
            {
                Data = data;
                Count = count;
            }

            internal byte[] Data { get; }
            internal int Count { get; }
        }
    }

    /// <summary>
    /// Turns a raw capture buffer into float samples.
    ///
    /// NAudio has this logic in SampleProviderConverters, but that class is
    /// internal to the library, so the mapping is spelled out here against the
    /// public per-format providers. Anything else is refused by name rather
    /// than mis-decoded — a wrong guess here would produce a file full of
    /// plausible-looking noise.
    /// </summary>
    internal static class WaveFormatSampleAdapter
    {
        internal static ISampleProvider ToSampleProvider(IWaveProvider source)
        {
            var format = source.WaveFormat;
            switch (format.Encoding)
            {
                case WaveFormatEncoding.Pcm:
                    switch (format.BitsPerSample)
                    {
                        case 8:
                            return new Pcm8BitToSampleProvider(source);
                        case 16:
                            return new Pcm16BitToSampleProvider(source);
                        case 24:
                            return new Pcm24BitToSampleProvider(source);
                        case 32:
                            return new Pcm32BitToSampleProvider(source);
                    }

                    break;

                case WaveFormatEncoding.IeeeFloat:
                    if (format.BitsPerSample == 32)
                    {
                        return new WaveToSampleProvider(source);
                    }

                    if (format.BitsPerSample == 64)
                    {
                        return new WaveToSampleProvider64(source);
                    }

                    break;
            }

            throw new NotSupportedException(
                $"Unsupported capture format: {format.Encoding} {format.BitsPerSample}-bit");
        }
    }

    /// <summary>
    /// Averages every channel into one. NAudio ships StereoToMonoSampleProvider,
    /// but a WASAPI render endpoint can legitimately be 6- or 8-channel (a
    /// surround-configured output), and that provider only accepts exactly two —
    /// so loopback needs the general case.
    /// </summary>
    internal sealed class MonoDownmixSampleProvider : ISampleProvider
    {
        private readonly ISampleProvider source;
        private readonly int sourceChannels;
        private float[] sourceBuffer = Array.Empty<float>();

        internal MonoDownmixSampleProvider(ISampleProvider source)
        {
            this.source = source;
            sourceChannels = source.WaveFormat.Channels;
            if (sourceChannels < 1)
            {
                throw new ArgumentException("Source has no channels", nameof(source));
            }

            WaveFormat = WaveFormat.CreateIeeeFloatWaveFormat(
                source.WaveFormat.SampleRate,
                1);
        }

        public WaveFormat WaveFormat { get; }

        public int Read(float[] buffer, int offset, int count)
        {
            var needed = count * sourceChannels;
            if (sourceBuffer.Length < needed)
            {
                sourceBuffer = new float[needed];
            }

            var read = source.Read(sourceBuffer, 0, needed);
            var frames = read / sourceChannels;
            for (var frame = 0; frame < frames; frame++)
            {
                var sum = 0f;
                var baseIndex = frame * sourceChannels;
                for (var channel = 0; channel < sourceChannels; channel++)
                {
                    sum += sourceBuffer[baseIndex + channel];
                }

                buffer[offset + frame] = sum / sourceChannels;
            }

            return frames;
        }
    }
}
