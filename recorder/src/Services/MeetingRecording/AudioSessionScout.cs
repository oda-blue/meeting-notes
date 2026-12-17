using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Linq;
using NAudio.CoreAudioApi;
using NAudio.CoreAudioApi.Interfaces;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// One render endpoint and whether anything is playing through it.
    /// </summary>
    internal sealed class EndpointAudio
    {
        internal EndpointAudio(
            string deviceId,
            string deviceName,
            bool hasForeignAudio,
            IReadOnlyList<string> processes)
        {
            DeviceId = deviceId;
            DeviceName = deviceName;
            HasForeignAudio = hasForeignAudio;
            Processes = processes;
        }

        internal string DeviceId { get; }
        internal string DeviceName { get; }

        /// <summary>
        /// A process other than this helper holds a render session in the
        /// active state on this endpoint.
        /// </summary>
        internal bool HasForeignAudio { get; }

        /// <summary>Process names behind that, for the log.</summary>
        internal IReadOnlyList<string> Processes { get; }
    }

    /// <summary>
    /// Asks Windows which endpoint a call is actually coming out of.
    ///
    /// Windows' three default roles are a statement of intent, not of fact: an
    /// app can be pointed at any endpoint in its own settings, and call apps
    /// commonly are. A machine can therefore have its communications default on
    /// one device while the call plays through another — and recording the role
    /// captures silence for the length of the call.
    ///
    /// The session list answers the question directly. Every app that is
    /// rendering holds an audio session on the endpoint it renders to, and that
    /// session says which process owns it and whether it is active. No audio is
    /// captured to find out and nothing is opened: it is an enumeration.
    /// </summary>
    internal static class AudioSessionScout
    {
        /// <summary>
        /// What is playing on each active render endpoint. Sessions belonging
        /// to this helper are excluded — the keep-alive is one of them, and a
        /// recorder that detected its own silence would be a fine joke.
        /// </summary>
        internal static IReadOnlyList<EndpointAudio> Survey(
            MMDeviceEnumerator enumerator,
            Action<string>? log = null)
        {
            var ownProcessId = Environment.ProcessId;
            var result = new List<EndpointAudio>();

            foreach (var device in AudioDeviceResolver.ActiveEndpoints(enumerator, DataFlow.Render))
            {
                try
                {
                    result.Add(Describe(device, ownProcessId));
                }
                catch (Exception ex)
                {
                    // A driver that refuses to enumerate its sessions must not
                    // take the survey (or the recording) down with it.
                    log?.Invoke($"Could not read audio sessions on '{device.FriendlyName}': {ex.Message}");
                }
                finally
                {
                    device.Dispose();
                }
            }

            return result;
        }

        private static EndpointAudio Describe(MMDevice device, int ownProcessId)
        {
            var processes = new List<string>();
            var sessions = device.AudioSessionManager.Sessions;

            for (var i = 0; i < sessions.Count; i++)
            {
                var session = sessions[i];
                if (session.State != AudioSessionState.AudioSessionStateActive) continue;

                var processId = (int)session.GetProcessID;
                // 0 is the system/idle pseudo-session, which is always present.
                if (processId == 0 || processId == ownProcessId) continue;

                processes.Add(ProcessName(processId));
            }

            return new EndpointAudio(
                device.ID,
                // FriendlyName is a slow property-store read; only needed when something plays.
                processes.Count > 0 ? device.FriendlyName : "",
                processes.Count > 0,
                processes);
        }

        private static string ProcessName(int processId)
        {
            try
            {
                using var process = Process.GetProcessById(processId);
                return process.ProcessName;
            }
            catch (Exception)
            {
                // Exited between the enumeration and the lookup.
                return $"pid {processId}";
            }
        }
    }

    /// <summary>
    /// What to do with a survey. Separated from the COM walk above so the
    /// decisions can be tested without audio hardware.
    /// </summary>
    internal static class AudioActivityPolicy
    {
        /// <summary>
        /// The endpoint to record, judged by what is playing right now.
        ///
        /// One endpoint playing is the answer. Several means a call beside a
        /// browser or a music player, and the tie goes to the role Windows
        /// reserves for calls, then to the ordinary default — a call recorder
        /// should land on the call. Nothing playing is not an answer at all:
        /// the caller falls back to the role order, because a user who presses
        /// record before dialling deserves a recording either way.
        /// </summary>
        internal static EndpointAudio? ChooseTarget(
            IReadOnlyList<EndpointAudio> survey,
            string? communicationsId,
            string? defaultId)
        {
            var playing = survey.Where(endpoint => endpoint.HasForeignAudio).ToList();
            if (playing.Count == 0) return null;
            if (playing.Count == 1) return playing[0];

            return playing.FirstOrDefault(endpoint => endpoint.DeviceId == communicationsId)
                ?? playing.FirstOrDefault(endpoint => endpoint.DeviceId == defaultId)
                ?? playing[0];
        }

        /// <summary>
        /// An endpoint that is playing while the session records a different
        /// one — the failure this whole mechanism exists to make visible,
        /// reported while the call is still happening rather than after it.
        /// </summary>
        internal static EndpointAudio? AudioElsewhere(
            IReadOnlyList<EndpointAudio> survey,
            string? recordedDeviceId)
        {
            var playing = survey.Where(endpoint => endpoint.HasForeignAudio).ToList();
            if (playing.Count == 0) return null;
            if (playing.Any(endpoint => endpoint.DeviceId == recordedDeviceId)) return null;

            return playing[0];
        }
    }
}
