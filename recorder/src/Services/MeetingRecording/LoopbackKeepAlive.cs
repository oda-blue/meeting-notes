using System;
using NAudio.CoreAudioApi;
using NAudio.Wave;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// Plays inaudible silence into the render endpoint being recorded, for as
    /// long as a session is recording.
    ///
    /// WASAPI loopback only produces packets while the endpoint's audio engine
    /// is running. With nothing playing, the engine idles and the capture goes
    /// completely quiet — no buffers at all, not buffers of zeros. A silent
    /// render client keeps the engine up, so loopback delivers a continuous
    /// stream of zeros through the quiet stretches of a call and system.wav
    /// stays on the same timeline as mic.wav.
    ///
    /// AudioStreamRecorder's gap filling is the backstop for when this cannot be
    /// started; belt and braces, because a silently shortened file is exactly
    /// the failure that is hardest to notice after the call is over.
    /// </summary>
    internal sealed class LoopbackKeepAlive : IDisposable
    {
        private readonly Action<string> log;
        private WasapiOut? output;
        private MMDevice? device;

        internal LoopbackKeepAlive(Action<string> log)
        {
            this.log = log;
        }

        internal bool Running { get; private set; }

        /// <summary>
        /// Best effort: a failure here degrades gap handling to padding, so it
        /// is logged and swallowed rather than failing the session.
        /// </summary>
        /// <param name="recordedEndpoint">
        /// The endpoint the loopback capture was opened on. It must be this one
        /// and not a default: each endpoint runs its own audio engine, so
        /// keeping a different device awake leaves the recorded one idle and
        /// delivering nothing — which is exactly what this class exists to
        /// prevent.
        /// </param>
        internal void TryStart(MMDeviceEnumerator enumerator, MMDevice recordedEndpoint)
        {
            try
            {
                // A separate MMDevice instance from the one the loopback capture
                // holds: NAudio caches an AudioClient per MMDevice, and the two
                // clients must be initialised independently.
                device = enumerator.GetDevice(recordedEndpoint.ID);
                var format = device.AudioClient.MixFormat;

                output = new WasapiOut(device, AudioClientShareMode.Shared, false, 200);
                output.Init(new SilenceProvider(format));
                output.Play();
                Running = true;
                log("Loopback keep-alive started (silent render client)");
            }
            catch (Exception ex)
            {
                log($"Loopback keep-alive unavailable ({ex.Message}); " +
                    "relying on gap filling to hold system.wav on the session clock");
                Cleanup();
            }
        }

        public void Dispose() => Cleanup();

        private void Cleanup()
        {
            Running = false;

            try
            {
                output?.Stop();
            }
            catch (Exception ex)
            {
                log($"Loopback keep-alive stop threw: {ex.Message}");
            }

            try
            {
                output?.Dispose();
            }
            catch (Exception ex)
            {
                log($"Loopback keep-alive dispose threw: {ex.Message}");
            }
            finally
            {
                output = null;
            }

            try
            {
                device?.Dispose();
            }
            catch (Exception ex)
            {
                log($"Loopback keep-alive device dispose threw: {ex.Message}");
            }
            finally
            {
                device = null;
            }
        }
    }
}
