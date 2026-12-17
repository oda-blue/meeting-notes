using System;
using System.Collections.Generic;
using System.Linq;
using NAudio.CoreAudioApi;
using WindowsHelper.Models;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// Picks the WASAPI endpoints a session records from.
    ///
    /// Two things make this less obvious than "use the default device".
    ///
    /// First, Windows has THREE defaults per direction, not one: Console,
    /// Multimedia, and Communications. A call app asks for the Communications
    /// endpoint, and Windows lets the user point that somewhere else entirely —
    /// a headset for calls, speakers for everything else. On such a machine,
    /// recording the Multimedia endpoint during a call captures silence while
    /// the conversation plays out of a device nobody is listening to. Since this
    /// is a call recorder, Communications is what the automatic choice follows,
    /// falling back to Multimedia when they are the same or unset.
    ///
    /// Second, the desktop side stores microphone preferences as Chromium device
    /// ids, which mean nothing to WASAPI. What the two worlds share is the
    /// endpoint's friendly name ("Microphone (Realtek(R) Audio)"), which is what
    /// Chromium reports as the track label — so preferences travel as names.
    /// </summary>
    internal static class AudioDeviceResolver
    {
        /// <summary>
        /// Chromium prefixes the entries that stand for the current system
        /// choice; the underlying endpoint name follows the separator.
        /// </summary>
        private static readonly string[] LabelPrefixes =
        {
            "Default - ",
            "Communications - ",
        };

        /// <summary>
        /// The automatic order for a call recorder. Communications first
        /// because that is where a call app's audio actually goes.
        /// </summary>
        private static readonly Role[] AutoRoleOrder =
        {
            Role.Communications,
            Role.Multimedia,
            Role.Console,
        };

        /// <summary>
        /// Set (per thread) when the last Resolve* call could not honour an explicit
        /// preference and fell back to the automatic choice. The session turns it
        /// into an issue so the UI can show it. Cleared at the start of each Resolve.
        /// </summary>
        [ThreadStatic] internal static string? LastFallbackWarning;

        /// <summary>Why the last automatic choice picked its device (for --list-devices).</summary>
        [ThreadStatic] internal static string? LastAutoReason;

        /// <summary>True for a WASAPI endpoint id such as {0.0.1.00000000}.{guid}.</summary>
        internal static bool LooksLikeEndpointId(string value) =>
            System.Text.RegularExpressions.Regex.IsMatch(
                value.Trim(), @"^\{[01]\.[01]\.[01]\.[0-9a-fA-F]{8}\}\.\{[0-9a-fA-F-]{36}\}$");

        internal static IReadOnlyList<MMDevice> ActiveEndpoints(
            MMDeviceEnumerator enumerator,
            DataFlow flow)
        {
            return enumerator.EnumerateAudioEndPoints(flow, DeviceState.Active)
                .Cast<MMDevice>()
                .ToList();
        }

        /// <summary>
        /// Resolve the capture endpoint to record the microphone from.
        /// Returns null when the machine has no active capture endpoint at all.
        /// </summary>
        internal static MMDevice? ResolveMicrophone(
            MMDeviceEnumerator enumerator,
            IReadOnlyList<string>? preferredNames,
            Action<string> log)
        {
            return Resolve(enumerator, DataFlow.Capture, preferredNames, "microphone", log);
        }

        /// <summary>
        /// Resolve the render endpoint whose loopback carries "what the PC is
        /// playing" — the far side of a call, plus every other sound.
        /// </summary>
        internal static MMDevice? ResolveSystemOutput(
            MMDeviceEnumerator enumerator,
            IReadOnlyList<string>? preferredNames,
            Action<string> log)
        {
            return Resolve(enumerator, DataFlow.Render, preferredNames, "system audio", log);
        }

        internal static MMDevice? Resolve(
            MMDeviceEnumerator enumerator,
            DataFlow flow,
            IReadOnlyList<string>? preferredNames,
            string what,
            Action<string> log)
        {
            LastFallbackWarning = null;
            LastAutoReason = null;
            var devices = ActiveEndpoints(enumerator, flow);
            var chosen = ResolveFrom(enumerator, devices, flow, preferredNames, what, log);

            // Release every enumerated endpoint but the one handed back: a
            // reconnecting recorder calls this repeatedly, and each unreleased
            // MMDevice is a COM object that would otherwise pile up.
            foreach (var device in devices)
            {
                if (ReferenceEquals(device, chosen)) continue;
                try { device.Dispose(); } catch { }
            }

            return chosen;
        }

        private static MMDevice? ResolveFrom(
            MMDeviceEnumerator enumerator,
            IReadOnlyList<MMDevice> devices,
            DataFlow flow,
            IReadOnlyList<string>? preferredNames,
            string what,
            Action<string> log)
        {
            if (devices.Count == 0)
            {
                log($"No active {flow} endpoints found for {what}");
                return null;
            }

            foreach (var rawName in preferredNames ?? Array.Empty<string>())
            {
                if (string.IsNullOrWhiteSpace(rawName)) continue;

                // Sentinels let the desktop side ask for a role by name rather
                // than pinning a device that may not exist on the next machine.
                var role = RoleSentinel(rawName);
                if (role.HasValue)
                {
                    var byRole = DefaultForRole(enumerator, flow, role.Value, log);
                    if (byRole != null)
                    {
                        log($"{what}: using the {role.Value} default -> '{byRole.FriendlyName}'");
                        return byRole;
                    }

                    continue;
                }

                // An endpoint id (stable across renames, unique among same-named devices).
                if (LooksLikeEndpointId(rawName))
                {
                    var byId = devices.FirstOrDefault(
                        d => string.Equals(d.ID, rawName.Trim(), StringComparison.OrdinalIgnoreCase));
                    if (byId != null)
                    {
                        log($"{what}: matched device id '{rawName}' -> '{byId.FriendlyName}'");
                        return byId;
                    }

                    LastFallbackWarning = $"{what}: device id '{rawName}' is not an active endpoint (unplugged, disabled or gone); using the automatic choice instead";
                    log("WARNING " + LastFallbackWarning);
                    continue;
                }

                var match = MatchByName(devices, NormalizeLabel(rawName));
                if (match != null)
                {
                    log($"{what}: matched preference '{rawName}' -> '{match.FriendlyName}'");
                    return match;
                }
            }

            if (preferredNames is { Count: > 0 })
            {
                if (LastFallbackWarning == null)
                {
                    LastFallbackWarning = $"{what}: the requested device is not connected; using the automatic choice instead";
                    log("WARNING " + LastFallbackWarning);
                }
            }

            return Automatic(enumerator, devices, flow, what, log);
        }

        /// <summary>
        /// What is playing now, then Communications, then Multimedia, then
        /// Console, then any active endpoint.
        ///
        /// The roles come second because they describe intent and the session
        /// list describes fact: an app pointed at a particular endpoint in its
        /// own settings renders there no matter which device holds the
        /// communications role, and recording the role then captures silence
        /// for the length of the call.
        /// </summary>
        private static MMDevice? Automatic(
            MMDeviceEnumerator enumerator,
            IReadOnlyList<MMDevice> devices,
            DataFlow flow,
            string what,
            Action<string> log)
        {
            if (flow == DataFlow.Render)
            {
                var playing = PlayingEndpoint(enumerator, devices, log);
                if (playing != null)
                {
                    LastAutoReason = "playing";
                    log($"{what}: automatic choice follows the audio -> '{playing.FriendlyName}'");
                    return playing;
                }
            }

            foreach (var role in AutoRoleOrder)
            {
                var device = DefaultForRole(enumerator, flow, role, log);
                if (device == null) continue;
                LastAutoReason = role.ToString().ToLowerInvariant() + "-default";
                log($"{what}: automatic choice is the {role} default -> '{device.FriendlyName}'");
                return device;
            }

            LastAutoReason = "first-active";
            log($"{what}: no default endpoint; using the first active one -> '{devices[0].FriendlyName}'");
            return devices[0];
        }

        /// <summary>
        /// The endpoint something is currently rendering to, if that question
        /// has one answer. Returns the instance from <paramref name="devices"/>
        /// so the caller owns exactly one object per endpoint.
        /// </summary>
        private static MMDevice? PlayingEndpoint(
            MMDeviceEnumerator enumerator,
            IReadOnlyList<MMDevice> devices,
            Action<string> log)
        {
            try
            {
                var survey = AudioSessionScout.Survey(enumerator, log);
                var target = AudioActivityPolicy.ChooseTarget(
                    survey,
                    DefaultIdForRole(enumerator, Role.Communications),
                    DefaultIdForRole(enumerator, Role.Multimedia));
                if (target == null) return null;

                log($"Audio is playing on '{target.DeviceName}' ({string.Join(", ", target.Processes)})");
                return devices.FirstOrDefault(device => device.ID == target.DeviceId);
            }
            catch (Exception ex)
            {
                // Never worth failing a recording over: the role order below is
                // a perfectly good answer.
                log($"Could not tell where audio is playing ({ex.Message}); falling back to the default roles");
                return null;
            }
        }

        private static string? DefaultIdForRole(MMDeviceEnumerator enumerator, Role role)
        {
            try
            {
                if (!enumerator.HasDefaultAudioEndpoint(DataFlow.Render, role)) return null;
                using var device = enumerator.GetDefaultAudioEndpoint(DataFlow.Render, role);
                return device.ID;
            }
            catch (Exception)
            {
                return null;
            }
        }

        private static MMDevice? DefaultForRole(
            MMDeviceEnumerator enumerator,
            DataFlow flow,
            Role role,
            Action<string> log)
        {
            try
            {
                return enumerator.HasDefaultAudioEndpoint(flow, role)
                    ? enumerator.GetDefaultAudioEndpoint(flow, role)
                    : null;
            }
            catch (Exception ex)
            {
                log($"Default {flow}/{role} endpoint lookup failed: {ex.Message}");
                return null;
            }
        }

        /// <summary>Maps the role sentinels to their <see cref="Role"/>.</summary>
        private static Role? RoleSentinel(string value)
        {
            var trimmed = value.Trim();
            if (string.Equals(trimmed, MeetingAudioDeviceSelection.Communications, StringComparison.OrdinalIgnoreCase))
                return Role.Communications;
            if (string.Equals(trimmed, MeetingAudioDeviceSelection.Multimedia, StringComparison.OrdinalIgnoreCase))
                return Role.Multimedia;
            if (string.Equals(trimmed, MeetingAudioDeviceSelection.Console, StringComparison.OrdinalIgnoreCase))
                return Role.Console;
            return null;
        }

        private static MMDevice? MatchByName(IReadOnlyList<MMDevice> devices, string name)
        {
            if (string.IsNullOrWhiteSpace(name)) return null;

            // Exact first: two endpoints can share a substring ("Microphone
            // Array" vs "Microphone"), and the exact name is what Chromium
            // reports for a device it actually opened.
            var exact = devices.FirstOrDefault(
                device => string.Equals(device.FriendlyName, name, StringComparison.OrdinalIgnoreCase));
            if (exact != null) return exact;

            return devices.FirstOrDefault(
                device => device.FriendlyName.IndexOf(name, StringComparison.OrdinalIgnoreCase) >= 0
                          || name.IndexOf(device.FriendlyName, StringComparison.OrdinalIgnoreCase) >= 0);
        }

        private static string NormalizeLabel(string label)
        {
            var value = (label ?? string.Empty).Trim();
            foreach (var prefix in LabelPrefixes)
            {
                if (value.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
                {
                    return value.Substring(prefix.Length).Trim();
                }
            }

            return value;
        }

        /// <summary>
        /// Describe every active endpoint so the desktop side can offer them,
        /// marking which one each Windows role currently points at.
        /// </summary>
        internal static List<AudioEndpointInfo> Describe(
            MMDeviceEnumerator enumerator,
            DataFlow flow)
        {
            var defaults = new Dictionary<Role, string>();
            foreach (var role in AutoRoleOrder)
            {
                try
                {
                    if (enumerator.HasDefaultAudioEndpoint(flow, role))
                    {
                        defaults[role] = enumerator.GetDefaultAudioEndpoint(flow, role).ID;
                    }
                }
                catch
                {
                    // A role with no default is simply absent from the map.
                }
            }

            return ActiveEndpoints(enumerator, flow)
                .Select(device => new AudioEndpointInfo
                {
                    Name = device.FriendlyName,
                    IsDefault = defaults.TryGetValue(Role.Multimedia, out var mm) && mm == device.ID,
                    IsDefaultCommunications =
                        defaults.TryGetValue(Role.Communications, out var comms) && comms == device.ID,
                })
                .ToList();
        }

        /// <summary>
        /// Exposed for tests: the label normalisation and matching rules above,
        /// without needing real endpoints.
        /// </summary>
        internal static string? MatchName(IReadOnlyList<string> endpointNames, string preferredLabel)
        {
            var name = NormalizeLabel(preferredLabel);
            if (string.IsNullOrWhiteSpace(name)) return null;

            var exact = endpointNames.FirstOrDefault(
                endpoint => string.Equals(endpoint, name, StringComparison.OrdinalIgnoreCase));
            if (exact != null) return exact;

            return endpointNames.FirstOrDefault(
                endpoint => endpoint.IndexOf(name, StringComparison.OrdinalIgnoreCase) >= 0
                            || name.IndexOf(endpoint, StringComparison.OrdinalIgnoreCase) >= 0);
        }

        /// <summary>Exposed for tests: which role a sentinel selects.</summary>
        internal static string? RoleSentinelName(string value) => RoleSentinel(value)?.ToString();
    }
}
