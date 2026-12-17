using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Linq;
using System.Text.Json;
using System.Threading;
using System.Threading.Tasks;
using NAudio.CoreAudioApi;
using NAudio.Wave;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// `mn-recorder --list-devices [--levels MS]`: every capture/render endpoint
    /// (any state), what the automatic choice would pick, and optionally the
    /// peak level seen on each active one. Runs only on request, never while recording.
    /// </summary>
    internal static class DeviceLister
    {
        private sealed class Entry
        {
            public string id = "";
            public string name = "";
            public string state = "";
            public bool isDefault;
            public bool isDefaultCommunications;
            public bool? muted;
            public double? volume;
            public int? channels;
            public int? sampleRate;
            public double? peak;
            public string? peakSource;
            public long? peakBytes;
            public string? peakError;
            public MMDevice? Device;
        }

        private static string StateName(DeviceState s) => s switch
        {
            DeviceState.Active => "active",
            DeviceState.Disabled => "disabled",
            DeviceState.NotPresent => "notpresent",
            DeviceState.Unplugged => "unplugged",
            _ => s.ToString().ToLowerInvariant(),
        };

        private static string? DefaultId(MMDeviceEnumerator en, DataFlow flow, Role role)
        {
            try
            {
                if (!en.HasDefaultAudioEndpoint(flow, role)) return null;
                using var d = en.GetDefaultAudioEndpoint(flow, role);
                return d.ID;
            }
            catch { return null; }
        }

        private static List<Entry> Enumerate(MMDeviceEnumerator en, DataFlow flow)
        {
            var cons = DefaultId(en, flow, Role.Console);
            var mm = DefaultId(en, flow, Role.Multimedia);
            var comm = DefaultId(en, flow, Role.Communications);
            var list = new List<Entry>();
            foreach (var d in en.EnumerateAudioEndPoints(flow, DeviceState.All))
            {
                var e = new Entry { Device = d };
                try { e.id = d.ID; } catch { }
                try { e.name = d.FriendlyName; } catch { e.name = ""; }
                e.state = StateName(d.State);
                e.isDefault = e.id == cons || e.id == mm;
                e.isDefaultCommunications = e.id == comm;
                if (d.State == DeviceState.Active)
                {
                    try { var v = d.AudioEndpointVolume; e.muted = v.Mute; e.volume = Math.Round(v.MasterVolumeLevelScalar, 4); } catch { }
                    try { var f = d.AudioClient.MixFormat; e.channels = f.Channels; e.sampleRate = f.SampleRate; } catch { }
                }
                list.Add(e);
            }
            return list;
        }

        /// <summary>Peak of one capture endpoint: open it briefly and look at the delivered samples.</summary>
        private static void MeasureCapture(Entry e, int ms)
        {
            e.peakSource = "capture";
            double peak = 0;
            long bytes = 0;
            try
            {
                using var cap = new WasapiCapture(e.Device!);
                cap.DataAvailable += (_, a) =>
                {
                    var wf = cap.WaveFormat;
                    double p = 0;
                    lock (e) bytes += a.BytesRecorded;
                    var isFloat = wf.Encoding == WaveFormatEncoding.IeeeFloat
                        || (wf is WaveFormatExtensible x && x.SubFormat == new Guid("00000003-0000-0010-8000-00aa00389b71"));
                    if (isFloat)
                    {
                        for (var i = 0; i + 4 <= a.BytesRecorded; i += 4)
                            p = Math.Max(p, Math.Abs(BitConverter.ToSingle(a.Buffer, i)));
                    }
                    else if (wf.BitsPerSample == 16)
                    {
                        for (var i = 0; i + 2 <= a.BytesRecorded; i += 2)
                            p = Math.Max(p, Math.Abs(BitConverter.ToInt16(a.Buffer, i) / 32768.0));
                    }
                    else if (wf.BitsPerSample == 32)
                    {
                        for (var i = 0; i + 4 <= a.BytesRecorded; i += 4)
                            p = Math.Max(p, Math.Abs(BitConverter.ToInt32(a.Buffer, i) / 2147483648.0));
                    }
                    else if (wf.BitsPerSample == 24)
                    {
                        for (var i = 0; i + 3 <= a.BytesRecorded; i += 3)
                        {
                            var v = a.Buffer[i] | (a.Buffer[i + 1] << 8) | ((sbyte)a.Buffer[i + 2] << 16);
                            p = Math.Max(p, Math.Abs(v / 8388608.0));
                        }
                    }
                    lock (e) peak = Math.Max(peak, p);
                };
                cap.StartRecording();
                Thread.Sleep(ms);
                cap.StopRecording();
            }
            catch (Exception ex) { e.peakError = ex.Message; }
            lock (e) { e.peak = Math.Round(Math.Min(1.0, peak), 5); e.peakBytes = bytes; }
        }

        /// <summary>Peak of one render endpoint: the endpoint meter, polled (nothing is played).</summary>
        private static void MeasureRender(Entry e, int ms)
        {
            e.peakSource = "meter";
            double peak = 0;
            try
            {
                var meter = e.Device!.AudioMeterInformation;
                var sw = Stopwatch.StartNew();
                do
                {
                    peak = Math.Max(peak, meter.MasterPeakValue);
                    Thread.Sleep(20);
                } while (sw.ElapsedMilliseconds < ms);
                peak = Math.Max(peak, meter.MasterPeakValue);
            }
            catch (Exception ex) { e.peakError = ex.Message; }
            e.peak = Math.Round(Math.Min(1.0, peak), 5);
        }

        internal static string Run(int? levelsMs)
        {
            using var en = new MMDeviceEnumerator();
            var capture = Enumerate(en, DataFlow.Capture);
            var render = Enumerate(en, DataFlow.Render);

            if (levelsMs is int ms)
            {
                var tasks = new List<Task>();
                foreach (var e in capture.Where(x => x.state == "active"))
                    tasks.Add(Task.Factory.StartNew(() => MeasureCapture(e, ms), TaskCreationOptions.LongRunning));
                foreach (var e in render.Where(x => x.state == "active"))
                    tasks.Add(Task.Factory.StartNew(() => MeasureRender(e, ms), TaskCreationOptions.LongRunning));
                Task.WaitAll(tasks.ToArray());
            }

            object? Auto(DataFlow flow)
            {
                try
                {
                    using var d = AudioDeviceResolver.Resolve(en, flow, null,
                        flow == DataFlow.Capture ? "microphone" : "system audio", _ => { });
                    if (d == null) return null;
                    var reason = AudioDeviceResolver.LastAutoReason ?? "unknown";
                    return new { id = d.ID, name = d.FriendlyName, reason };
                }
                catch (Exception ex) { return new { error = ex.Message }; }
            }

            object Out(Entry e) => levelsMs == null
                ? new { e.id, e.name, e.state, e.isDefault, e.isDefaultCommunications, e.muted, e.volume, e.channels, e.sampleRate }
                : new { e.id, e.name, e.state, e.isDefault, e.isDefaultCommunications, e.muted, e.volume, e.channels, e.sampleRate, e.peak, e.peakSource, e.peakBytes, e.peakError };

            var result = new
            {
                capture = capture.Select(Out).ToList(),
                render = render.Select(Out).ToList(),
                auto = new { mic = Auto(DataFlow.Capture), system = Auto(DataFlow.Render) },
                levelsMs,
            };
            foreach (var e in capture.Concat(render)) { try { e.Device?.Dispose(); } catch { } }
            return JsonSerializer.Serialize(result, new JsonSerializerOptions
            {
                DefaultIgnoreCondition = System.Text.Json.Serialization.JsonIgnoreCondition.Never,
            });
        }
    }
}
