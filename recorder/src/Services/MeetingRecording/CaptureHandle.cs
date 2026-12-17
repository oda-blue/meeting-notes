using System;
using NAudio.CoreAudioApi;
using NAudio.Wave;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// Everything that has to be released together when one capture endpoint
    /// is given up: the capture itself, the MMDevice it was opened on, and the
    /// loopback keep-alive riding on that endpoint (system audio only).
    /// A reconnect makes a new one and disposes the old one, so nothing from a
    /// dead endpoint stays alive.
    /// </summary>
    internal sealed class CaptureHandle : IDisposable
    {
        private readonly Action<string>? log;
        private bool disposed;

        internal CaptureHandle(
            IWaveIn capture,
            MMDevice device,
            IDisposable? extra,
            Action<string>? log = null)
        {
            Capture = capture;
            Device = device;
            Extra = extra;
            this.log = log;
            DeviceName = device.FriendlyName;
            DeviceId = device.ID;
        }

        internal IWaveIn Capture { get; }
        internal MMDevice Device { get; }
        internal IDisposable? Extra { get; }
        internal string DeviceName { get; }
        internal string DeviceId { get; }

        public void Dispose()
        {
            if (disposed) return;
            disposed = true;

            try { Extra?.Dispose(); }
            catch (Exception ex) { log?.Invoke($"Keep-alive dispose threw: {ex.Message}"); }

            try { Capture.Dispose(); }
            catch (Exception ex) { log?.Invoke($"Capture dispose threw: {ex.Message}"); }

            try { Device.Dispose(); }
            catch (Exception ex) { log?.Invoke($"Device dispose threw: {ex.Message}"); }
        }
    }

    /// <summary>
    /// Opens (or re-opens) a capture endpoint. <paramref name="currentDeviceId"/>
    /// is the endpoint now in use, or null when it is already dead. When it is
    /// non-null and the resolver picks that same endpoint again,
    /// <paramref name="unchanged"/> is set and null is returned (nothing opened).
    /// Returns null when no endpoint is available.
    /// </summary>
    internal delegate CaptureHandle? CaptureOpener(string? currentDeviceId, out bool unchanged);

    /// <summary>
    /// Line-per-event notifications from the recorder to the process owner
    /// (mn-recorder prints them as JSON on stdout).
    /// </summary>
    internal static class RecorderEvents
    {
        internal static Action<string, string, string?>? Handler;

        internal static void Raise(string ev, string stream, string? detail)
        {
            try { Handler?.Invoke(ev, stream, detail); }
            catch { }
        }
    }
}
