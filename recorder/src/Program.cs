using System;
using System.Collections.Generic;
using System.IO;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Threading;
using System.Threading.Tasks;
using WindowsHelper.Models;
using WindowsHelper.Services.MeetingRecording;

namespace WindowsHelper
{
    /// <summary>
    /// mn-recorder --out &lt;folder&gt; [--mic NAME] [--system NAME] [--no-system]
    /// Stops on "stop" on stdin, stdin EOF (parent died) or Ctrl+C.
    /// stdout: one JSON object per line (start / status / stopped / error).
    /// stderr: free-form log lines.
    /// </summary>
    internal static class Program
    {
        private static readonly JsonSerializerOptions Json = new()
        {
            DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
        };
        private static readonly object OutLock = new();

        private static void Emit(object value)
        {
            var line = JsonSerializer.Serialize(value, Json);
            lock (OutLock)
            {
                Console.Out.WriteLine(line);
                Console.Out.Flush();
            }
        }

        private static object Brief(MeetingRecordingStreamStatus s) => new
        {
            active = s.Active,
            receivingAudio = s.ReceivingAudio,
            device = s.Device,
            bytes = s.BytesWritten,
            durationMs = s.DurationMs,
            paddedMs = s.PaddedMs,
            error = s.Error,
            reconnects = s.Reconnects,
            reconnecting = s.Reconnecting,
        };

        private static string SessionIdFor(string dir)
        {
            var n = Path.GetFileName(Path.TrimEndingDirectorySeparator(dir));
            return string.IsNullOrEmpty(n) ? "session" : n;
        }

        private static int Main(string[] args)
        {
            string? outDir = null;
            string? mic = null, sys = null;
            var captureSystem = true;
            var listDevices = false;
            int? levelsMs = null;
            var watchLevels = false;
            var intervalMs = 150;
            for (var i = 0; i < args.Length; i++)
            {
                switch (args[i])
                {
                    case "--out": outDir = i + 1 < args.Length ? args[++i] : null; break;
                    case "--mic": mic = i + 1 < args.Length ? args[++i] : null; break;
                    case "--system": sys = i + 1 < args.Length ? args[++i] : null; break;
                    case "--no-system": captureSystem = false; break;
                    case "--list-devices": listDevices = true; break;
                    case "--watch-levels": watchLevels = true; break;
                    case "--interval":
                        if (i + 1 < args.Length && int.TryParse(args[++i], out var iv) && iv > 0) intervalMs = Math.Max(50, iv);
                        else { Console.Error.WriteLine("--interval needs a number of milliseconds"); return 2; }
                        break;
                    case "--levels":
                        if (i + 1 < args.Length && int.TryParse(args[++i], out var lv) && lv > 0) levelsMs = Math.Min(lv, 30000);
                        else { Console.Error.WriteLine("--levels needs a positive number of milliseconds"); return 2; }
                        break;
                    default:
                        Console.Error.WriteLine("usage: mn-recorder --out <folder> [--mic NAME] [--system NAME] [--no-system] | --list-devices [--levels MS]");
                        return 2;
                }
            }
            if (watchLevels)
            {
                Console.OutputEncoding = new System.Text.UTF8Encoding(false);
                using var wstop = new ManualResetEventSlim(false);
                Console.CancelKeyPress += (_, e) => { e.Cancel = true; wstop.Set(); };
                var wlock = new object();
                var wthread = new Thread(() =>
                {
                    try
                    {
                        string? line;
                        while ((line = Console.In.ReadLine()) != null)
                            if (line.Trim().Equals("stop", StringComparison.OrdinalIgnoreCase)) break;
                    }
                    catch { }
                    wstop.Set();
                }) { IsBackground = true };
                wthread.Start();
                try
                {
                    using var rawOut = Console.OpenStandardOutput();
                    var w = new LevelWatcher(mic, sys, intervalMs, wstop, rawOut,
                        line => { lock (wlock) { Console.Out.WriteLine(line); Console.Out.Flush(); } },
                        m => Console.Error.WriteLine($"[{DateTime.Now:HH:mm:ss.fff}] {m}"));
                    return w.Run();
                }
                catch (Exception ex)
                {
                    Console.Out.WriteLine(JsonSerializer.Serialize(new { type = "error", message = ex.Message }));
                    return 1;
                }
            }
            if (listDevices)
            {
                Console.OutputEncoding = new System.Text.UTF8Encoding(false);
                try
                {
                    Console.Out.WriteLine(DeviceLister.Run(levelsMs));
                    Console.Out.Flush();
                    return 0;
                }
                catch (Exception ex)
                {
                    Console.Out.WriteLine(JsonSerializer.Serialize(new { type = "error", message = ex.Message }));
                    return 1;
                }
            }
            if (string.IsNullOrWhiteSpace(outDir))
            {
                Console.Error.WriteLine("usage: mn-recorder --out <folder> [--mic NAME] [--system NAME] [--no-system] | --list-devices [--levels MS]");
                return 2;
            }
            outDir = Path.GetFullPath(outDir);
            Console.OutputEncoding = new System.Text.UTF8Encoding(false);

            Action<string> log = m => Console.Error.WriteLine($"[{DateTime.Now:HH:mm:ss.fff}] {m}");

            using var stopSignal = new ManualResetEventSlim(false);
            Console.CancelKeyPress += (_, e) => { e.Cancel = true; stopSignal.Set(); };
            AppDomain.CurrentDomain.ProcessExit += (_, _) => stopSignal.Set();

            RecorderEvents.Handler = (ev, stream, detail) => Emit(new
            {
                type = ev,
                @event = ev,
                stream,
                reason = ev == "reconnecting" ? detail : null,
                device = ev == "reconnected" ? detail : null,
            });

            using var service = new MeetingRecordingService(
                status => Emit(new
                {
                    type = "status",
                    state = status.State,
                    elapsedMs = status.ElapsedMs,
                    mic = Brief(status.Mic),
                    system = Brief(status.System),
                    unrecordedAudioDevice = status.UnrecordedAudioDevice,
                    issues = status.Issues,
                }),
                log);

            var startParams = new StartMeetingRecordingParams
            {
                SessionId = SessionIdFor(outDir),
                OutputDirectory = outDir,
                MicrophoneNames = mic == null ? null : new List<string> { mic },
                SystemAudioDeviceNames = sys == null ? null : new List<string> { sys },
                CaptureSystemAudio = captureSystem,
                TargetSampleRate = 16000,
                StartedAt = DateTimeOffset.Now.ToString("o"),
                AppVersion = "mn-recorder",
            };

            StartMeetingRecordingResult start;
            try
            {
                start = service.StartAsync(startParams).GetAwaiter().GetResult();
            }
            catch (Exception ex)
            {
                Emit(new { type = "error", message = ex.Message });
                return 1;
            }
            if (!start.Success)
            {
                Emit(new { type = "error", message = start.Message, issues = start.Issues });
                return 1;
            }
            Emit(new { type = "started", outputDirectory = start.OutputDirectory, message = start.Message, issues = start.Issues });

            // stdin watcher: "stop" or EOF ends the session.
            var stdinTask = Task.Run(() =>
            {
                try
                {
                    string? line;
                    while ((line = Console.In.ReadLine()) != null)
                    {
                        if (line.Trim().Equals("stop", StringComparison.OrdinalIgnoreCase)) break;
                    }
                }
                catch { }
                stopSignal.Set();
            });

            stopSignal.Wait();

            var stop = service.StopAsync(new StopMeetingRecordingParams { SessionId = start.SessionId })
                .GetAwaiter().GetResult();
            Emit(new
            {
                type = "stopped",
                success = stop.Success,
                message = stop.Message,
                durationMs = stop.DurationMs,
                mic = stop.Mic == null ? null : Brief(stop.Mic),
                system = stop.System == null ? null : Brief(stop.System),
                issues = stop.Issues,
            });
            return 0;
        }
    }
}
