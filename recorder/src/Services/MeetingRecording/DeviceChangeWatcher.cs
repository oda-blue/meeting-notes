using System;
using NAudio.CoreAudioApi;
using NAudio.CoreAudioApi.Interfaces;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// Windows device notifications, reduced to "something may have moved".
    /// Runs on COM notification threads, so the callback must only signal.
    /// Reasons: "default-changed" (any role, any flow), "device-state" and
    /// "device-removed" (the callback decides whether the id is ours).
    /// </summary>
    internal sealed class DeviceChangeWatcher : IMMNotificationClient
    {
        private readonly Action<DataFlow, string, string?> onEvent;

        internal DeviceChangeWatcher(Action<DataFlow, string, string?> onEvent)
        {
            this.onEvent = onEvent;
        }

        public void OnDefaultDeviceChanged(DataFlow flow, Role role, string defaultDeviceId) =>
            Safe(flow, "default-changed", defaultDeviceId);

        public void OnDeviceStateChanged(string deviceId, DeviceState newState)
        {
            if (newState == DeviceState.Active) return;
            // Flow is unknown from the id alone: notify both; each recorder
            // ignores ids that are not its own.
            Safe(DataFlow.Render, "device-state", deviceId);
            Safe(DataFlow.Capture, "device-state", deviceId);
        }

        public void OnDeviceRemoved(string deviceId)
        {
            Safe(DataFlow.Render, "device-removed", deviceId);
            Safe(DataFlow.Capture, "device-removed", deviceId);
        }

        public void OnDeviceAdded(string pwstrDeviceId) { }

        public void OnPropertyValueChanged(string pwstrDeviceId, PropertyKey key) { }

        private void Safe(DataFlow flow, string reason, string? id)
        {
            try { onEvent(flow, reason, id); }
            catch { }
        }
    }
}
