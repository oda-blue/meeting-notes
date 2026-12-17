using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using System.Threading;
using NAudio.CoreAudioApi;
using NAudio.Wave;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// `mn-recorder --watch-levels`: opens one capture endpoint and one render
    /// endpoint once, then prints one JSON line of peak levels per interval until
    /// told to stop. Nothing is enumerated or re-created inside the loop.
    /// </summary>
    internal sealed class LevelWatcher
    {
        private const int SampleMs = 25;
        private const int RetryMs = 3000;

        private readonly string? micSpec, sysSpec;
        private readonly int intervalMs;
        private readonly ManualResetEventSlim stop;
        private readonly Action<string> write;
        private readonly Action<string> log;
        private readonly MMDeviceEnumerator en = new();
        private readonly Stopwatch clock = Stopwatch.StartNew();
        private readonly StringBuilder sb = new(256);
        private readonly System.IO.Stream raw;
        private readonly byte[] ob = new byte[4096];   // reused output line buffer (no per-line allocation)
        private int on;

        private static readonly byte[] BNull = Encoding.ASCII.GetBytes("null");
        private static readonly byte[] BTrue = Encoding.ASCII.GetBytes("true");
        private static readonly byte[] BFalse = Encoding.ASCII.GetBytes("false");
        private static readonly byte[] BLevels = Encoding.ASCII.GetBytes("{\"type\":\"levels\",\"mic\":");
        private static readonly byte[] BSystem = Encoding.ASCII.GetBytes(",\"system\":");
        private static readonly byte[] BMuted = Encoding.ASCII.GetBytes(",\"muted\":");
        private static readonly byte[] BReceiving = Encoding.ASCII.GetBytes(",\"receiving\":");
        private static readonly byte[] BEnd = Encoding.ASCII.GetBytes("}");
        private static readonly byte[] BEndLine = Encoding.ASCII.GetBytes("}" + (char)10);

        private void Put(byte[] b) { b.CopyTo(ob, on); on += b.Length; }
        private void PutPeak(double v)
        {
            if (v > 1) v = 1;
            v.TryFormat(ob.AsSpan(on), out var w, "0.#####", CultureInfo.InvariantCulture);
            on += w;
        }
        private static byte[] MutedBytes(string? m) => m == "true" ? BTrue : m == "false" ? BFalse : BNull;

        private sealed class Side
        {
            public DataFlow Flow;
            public string? Spec;               // null = automatic
            public MMDevice? Device;
            public AudioEndpointVolume? Volume;
            public WasapiCapture? Capture;
            public AudioMeterInformation? Meter;
            public string IdJson = "null", NameJson = "null", ReasonJson = "null";
            public string? Id;
            public string? AutoDefaultId;      // default role id at open time (automatic + role-based only)
            public volatile bool Broken;
            public double Peak;                // accumulated max for the current interval
            public readonly object Lock = new();
            public long LastDataMs = -100000;
            public string? Muted = "null";
            public byte[] Head = Array.Empty<byte>();   // {"id":..,"name":..,"peak":  (UTF-8, built once per open)
            public bool EverOpened;
        }

        private readonly Side mic = new() { Flow = DataFlow.Capture };
        private readonly Side sys = new() { Flow = DataFlow.Render };
        private readonly List<string> issues = new();

        internal LevelWatcher(string? micSpec, string? sysSpec, int intervalMs, ManualResetEventSlim stop,
            System.IO.Stream raw, Action<string> write, Action<string> log)
        {
            this.micSpec = micSpec; this.sysSpec = sysSpec;
            this.intervalMs = Math.Max(50, intervalMs);
            this.stop = stop; this.raw = raw; this.write = write; this.log = log;
            mic.Spec = IsAuto(micSpec) ? null : micSpec;
            sys.Spec = IsAuto(sysSpec) ? null : sysSpec;
        }

        private static bool IsAuto(string? s) =>
            string.IsNullOrWhiteSpace(s) || s.Trim().Equals("@auto", StringComparison.OrdinalIgnoreCase);

        private static string J(string? s) => s == null ? "null" : JsonSerializer.Serialize(s);

        private static string? DefaultId(MMDeviceEnumerator en, DataFlow flow)
        {
            try
            {
                if (!en.HasDefaultAudioEndpoint(flow, Role.Communications)) return null;
                using var d = en.GetDefaultAudioEndpoint(flow, Role.Communications);
                return d.ID;
            }
            catch { return null; }
        }

        private bool Open(Side s, bool first)
        {
            Close(s);
            try
            {
                var names = s.Spec == null ? null : new List<string> { s.Spec };
                var dev = AudioDeviceResolver.Resolve(en, s.Flow, names,
                    s.Flow == DataFlow.Capture ? "microphone" : "system audio", log);
                var warn = AudioDeviceResolver.LastFallbackWarning;
                var reason = AudioDeviceResolver.LastAutoReason;
                if (first && warn != null)
                    issues.Add("{\"stream\":\"" + (s.Flow == DataFlow.Capture ? "mic" : "system")
                        + "\",\"code\":\"device-fallback\",\"message\":" + J(warn) + "}");
                if (dev == null) return false;

                s.Device = dev;
                s.Id = dev.ID;
                s.IdJson = J(dev.ID);
                s.NameJson = J(dev.FriendlyName);
                s.Head = Encoding.UTF8.GetBytes("{\"id\":" + s.IdJson + ",\"name\":" + s.NameJson + ",\"peak\":");
                s.ReasonJson = J(reason ?? (s.Spec == null ? "unknown" : "requested"));
                s.AutoDefaultId = (s.Spec == null && reason != null && reason.EndsWith("-default")) ? DefaultId(en, s.Flow) : null;
                try { s.Volume = dev.AudioEndpointVolume; } catch { s.Volume = null; }

                if (s.Flow == DataFlow.Capture)
                {
                    var cap = new WasapiCapture(dev);
                    cap.DataAvailable += (_, a) => OnData(s, cap.WaveFormat, a.Buffer, a.BytesRecorded);
                    cap.RecordingStopped += (_, a) => s.Broken = true;
                    s.Capture = cap;
                    cap.StartRecording();
                }
                else
                {
                    s.Meter = dev.AudioMeterInformation;
                }
                s.Broken = false;
                s.EverOpened = true;
                return true;
            }
            catch (Exception ex)
            {
                log($"watch: could not open {s.Flow}: {ex.Message}");
                Close(s);
                return false;
            }
        }

        private void Close(Side s)
        {
            var cap = s.Capture; s.Capture = null;
            if (cap != null)
            {
                try { cap.StopRecording(); } catch { }
                try { cap.Dispose(); } catch { }
            }
            s.Meter = null; s.Volume = null;
            var d = s.Device; s.Device = null;
            try { d?.Dispose(); } catch { }
            lock (s.Lock) s.Peak = 0;
        }

        private void OnData(Side s, WaveFormat wf, byte[] buf, int n)
        {
            double p = 0;
            var isFloat = wf.Encoding == WaveFormatEncoding.IeeeFloat
                || (wf is WaveFormatExtensible x && x.SubFormat == new Guid("00000003-0000-0010-8000-00aa00389b71"));
            if (isFloat && wf.BitsPerSample == 32)
            {
                foreach (var f in MemoryMarshal.Cast<byte, float>(buf.AsSpan(0, n - n % 4)))
                { var a = Math.Abs(f); if (a > p) p = a; }
            }
            else if (wf.BitsPerSample == 16)
            {
                foreach (var v in MemoryMarshal.Cast<byte, short>(buf.AsSpan(0, n - n % 2)))
                { var a = Math.Abs(v / 32768.0); if (a > p) p = a; }
            }
            else if (wf.BitsPerSample == 32)
            {
                foreach (var v in MemoryMarshal.Cast<byte, int>(buf.AsSpan(0, n - n % 4)))
                { var a = Math.Abs(v / 2147483648.0); if (a > p) p = a; }
            }
            else if (wf.BitsPerSample == 24)
            {
                for (var i = 0; i + 3 <= n; i += 3)
                {
                    var v = buf[i] | (buf[i + 1] << 8) | ((sbyte)buf[i + 2] << 16);
                    var a = Math.Abs(v / 8388608.0); if (a > p) p = a;
                }
            }
            lock (s.Lock) { if (p > s.Peak) s.Peak = p; }
            Volatile.Write(ref s.LastDataMs, clock.ElapsedMilliseconds);
        }

        private static string Num(double v)
        {
            if (v > 1) v = 1;
            return v.ToString("0.#####", CultureInfo.InvariantCulture);
        }

        private void ReadMute(Side s)
        {
            try { s.Muted = s.Volume == null ? "null" : (s.Volume.Mute ? "true" : "false"); }
            catch { s.Muted = "null"; s.Broken = true; }
        }

        private void Describe(StringBuilder b, Side s)
        {
            b.Append("{\"id\":").Append(s.IdJson).Append(",\"name\":").Append(s.NameJson)
             .Append(",\"reason\":").Append(s.ReasonJson).Append('}');
        }

        internal int Run()
        {
            Open(mic, true);
            Open(sys, true);
            ReadMute(mic); ReadMute(sys);

            sb.Clear();
            sb.Append("{\"type\":\"watching\",\"mic\":");
            if (mic.Id == null) sb.Append("null"); else Describe(sb, mic);
            sb.Append(",\"system\":");
            if (sys.Id == null) sb.Append("null"); else Describe(sb, sys);
            sb.Append(",\"intervalMs\":").Append(intervalMs);
            if (issues.Count > 0) sb.Append(",\"issues\":[").Append(string.Join(",", issues)).Append(']');
            sb.Append('}');
            write(sb.ToString());

            long nextEmit = clock.ElapsedMilliseconds + intervalMs;
            long nextSlow = clock.ElapsedMilliseconds + 1000;
            long nextHealth = clock.ElapsedMilliseconds + RetryMs;
            double sysAcc = 0;
            var diag = Environment.GetEnvironmentVariable("MN_WATCH_DIAG");
            long nextDiag = clock.ElapsedMilliseconds + 60000;

            try
            {
                while (!stop.Wait(SampleMs))
                {
                    var now = clock.ElapsedMilliseconds;

                    if (now >= nextDiag)
                    {
                        nextDiag = now + 60000;
                        // NAudio allocates a few small objects per capture packet. With a tiny live set the
                        // runtime may not collect for a very long time, so the heap would keep growing; one
                        // cheap full collection a minute bounds it.
                        GC.Collect(2, GCCollectionMode.Forced, true, false);
                        if (diag != null) Diag(diag == "2" ? "1" : diag, now);
                    }

                    if (sys.Meter != null)
                    {
                        try { var v = sys.Meter.MasterPeakValue; if (v > sysAcc) sysAcc = v; }
                        catch { sys.Broken = true; }
                    }

                    if (now >= nextSlow)
                    {
                        nextSlow = now + 1000;
                        if (mic.Device != null) ReadMute(mic);
                        if (sys.Device != null) ReadMute(sys);
                    }

                    if (now >= nextHealth)
                    {
                        nextHealth = now + RetryMs;
                        Health(mic);
                        Health(sys);
                        if (mic.Device == null) { if (Open(mic, false)) ReadMute(mic); }
                        if (sys.Device == null) { if (Open(sys, false)) ReadMute(sys); }
                    }

                    if (now >= nextEmit)
                    {
                        nextEmit = now + intervalMs;
                        double mp;
                        lock (mic.Lock) { mp = mic.Peak; mic.Peak = 0; }
                        var micOk = mic.Device != null && !mic.Broken;
                        var sysOk = sys.Device != null && !sys.Broken;
                        var receiving = micOk && now - Volatile.Read(ref mic.LastDataMs) < 500;

                        on = 0;
                        Put(BLevels);
                        if (mic.Id == null) Put(BNull);
                        else
                        {
                            Put(mic.Head);
                            if (micOk) PutPeak(mp); else Put(BNull);
                            Put(BMuted); Put(micOk ? MutedBytes(mic.Muted) : BNull);
                            Put(BReceiving); Put(receiving ? BTrue : BFalse);
                            Put(BEnd);
                        }
                        Put(BSystem);
                        if (sys.Id == null) Put(BNull);
                        else
                        {
                            Put(sys.Head);
                            if (sysOk) PutPeak(sysAcc); else Put(BNull);
                            Put(BMuted); Put(sysOk ? MutedBytes(sys.Muted) : BNull);
                            Put(BEnd);
                        }
                        Put(BEndLine);
                        sysAcc = 0;
                        raw.Write(ob, 0, on);
                        raw.Flush();
                    }
                }
            }
            finally
            {
                Close(mic);
                Close(sys);
                en.Dispose();
            }
            return 0;
        }

        // Diagnostics only (MN_WATCH_DIAG=1 prints once a minute; =2 also forces a full GC and prints again).
        private void Diag(string mode, long now)
        {
            void Line(string tag)
            {
                using var pr = Process.GetCurrentProcess();
                var gi = GC.GetGCMemoryInfo();
                log($"[diag] {tag} t={now / 1000}s priv={pr.PrivateMemorySize64 / 1024}KB ws={pr.WorkingSet64 / 1024}KB " +
                    $"handles={pr.HandleCount} managed={GC.GetTotalMemory(false) / 1024}KB heap={gi.HeapSizeBytes / 1024}KB " +
                    $"gc0={GC.CollectionCount(0)} gc1={GC.CollectionCount(1)} gc2={GC.CollectionCount(2)} allocated={GC.GetTotalAllocatedBytes() / 1024}KB");
            }
            Line("tick");
            if (mode == "2")
            {
                GC.Collect(2, GCCollectionMode.Forced, true, true);
                GC.WaitForPendingFinalizers();
                GC.Collect(2, GCCollectionMode.Forced, true, true);
                Line("after-gc");
            }
        }

        /// <summary>Close a side that stopped working or whose default role moved, so Run reopens it.</summary>
        private void Health(Side s)
        {
            if (s.Device == null) return;
            var bad = s.Broken;
            if (!bad)
            {
                try { bad = s.Device.State != DeviceState.Active; } catch { bad = true; }
            }
            if (!bad && s.AutoDefaultId != null)
            {
                var cur = DefaultId(en, s.Flow);
                if (cur != null && cur != s.AutoDefaultId) bad = true;
            }
            if (bad) { log($"watch: {s.Flow} device changed; reopening"); Close(s); }
        }
    }
}
