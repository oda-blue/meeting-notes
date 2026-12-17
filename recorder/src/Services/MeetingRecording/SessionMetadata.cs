using System;
using System.Collections.Generic;
using System.IO;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace WindowsHelper.Services.MeetingRecording
{
    /// <summary>
    /// What metadata.json records, and why each field is there: enough for
    /// whatever reads the recording later (a transcription service, a person
    /// six months on) to know what the two WAV files are and how they line up,
    /// without having to guess from the audio.
    /// </summary>
    internal sealed class SessionMetadata
    {
        /// <summary>Bump when a field's meaning changes, not when one is added.</summary>
        [JsonPropertyName("schemaVersion")]
        public int SchemaVersion { get; set; } = 1;

        [JsonPropertyName("sessionId")]
        public string SessionId { get; set; } = string.Empty;

        [JsonPropertyName("app")]
        public AppInfo App { get; set; } = new();

        /// <summary>ISO 8601 UTC. The origin of both files' timelines.</summary>
        [JsonPropertyName("startedAt")]
        public string StartedAt { get; set; } = string.Empty;

        /// <summary>The same instant with the machine's offset, for humans.</summary>
        [JsonPropertyName("startedAtLocal")]
        public string StartedAtLocal { get; set; } = string.Empty;

        [JsonPropertyName("stoppedAt")]
        public string? StoppedAt { get; set; }

        /// <summary>Null until the session stops — including after a crash,
        /// which is itself the signal that the recording was cut short.</summary>
        [JsonPropertyName("durationMs")]
        public long? DurationMs { get; set; }

        [JsonPropertyName("alignment")]
        public AlignmentInfo Alignment { get; set; } = new();

        [JsonPropertyName("streams")]
        public Dictionary<string, StreamInfo> Streams { get; set; } = new();

        internal sealed class AppInfo
        {
            [JsonPropertyName("name")]
            public string Name { get; set; } = "Amical";

            [JsonPropertyName("version")]
            public string? Version { get; set; }

            [JsonPropertyName("helper")]
            public string Helper { get; set; } = "WindowsHelper";
        }

        internal sealed class AlignmentInfo
        {
            [JsonPropertyName("reference")]
            public string Reference { get; set; } = "startedAt";

            [JsonPropertyName("note")]
            public string Note { get; set; } =
                "Both files start at startedAt and are held on that wall clock: a stream that " +
                "delivers nothing (an idle WASAPI loopback, a stalled device) has the gap filled " +
                "with silence rather than skipped. The same sample offset in mic.wav and " +
                "system.wav therefore describes the same instant. paddedMs says how much of a " +
                "file is that filler, and driftMs how far the device clock ran from wall clock.";
        }

        internal sealed class StreamInfo
        {
            [JsonPropertyName("file")]
            public string File { get; set; } = string.Empty;

            /// <summary>"microphone" or "wasapi-loopback".</summary>
            [JsonPropertyName("captureMode")]
            public string CaptureMode { get; set; } = string.Empty;

            [JsonPropertyName("device")]
            public string? Device { get; set; }

            [JsonPropertyName("sourceSampleRate")]
            public int SourceSampleRate { get; set; }

            [JsonPropertyName("sourceChannels")]
            public int SourceChannels { get; set; }

            [JsonPropertyName("sampleRate")]
            public int SampleRate { get; set; }

            [JsonPropertyName("channels")]
            public int Channels { get; set; } = 1;

            [JsonPropertyName("encoding")]
            public string Encoding { get; set; } = "pcm_s16le";

            /// <summary>Session-clock offset of the endpoint's first buffer.</summary>
            [JsonPropertyName("startOffsetMs")]
            public long? StartOffsetMs { get; set; }

            [JsonPropertyName("durationMs")]
            public long? DurationMs { get; set; }

            /// <summary>Silence inserted to stay on the session clock.</summary>
            [JsonPropertyName("paddedMs")]
            public long PaddedMs { get; set; }

            /// <summary>Audio written minus wall clock: how far the device's own
            /// clock ran from the session's. Small values are normal.</summary>
            [JsonPropertyName("driftMs")]
            public long? DriftMs { get; set; }

            /// <summary>Buffers lost because the writer could not keep up.
            /// Non-zero means audio is genuinely missing from this file.</summary>
            [JsonPropertyName("droppedBuffers")]
            public long DroppedBuffers { get; set; }

            [JsonPropertyName("error")]
            public string? Error { get; set; }
        }
    }

    internal static class SessionMetadataWriter
    {
        private static readonly JsonSerializerOptions Options = new()
        {
            WriteIndented = true,
            DefaultIgnoreCondition = JsonIgnoreCondition.Never,
        };

        internal const string FileName = "metadata.json";

        /// <summary>
        /// Write metadata.json in place, via a temp file so a crash mid-write
        /// cannot leave a half-written document where a valid one used to be.
        /// Called once at start (durations still null) and again at stop.
        /// </summary>
        internal static string Write(string directory, SessionMetadata metadata)
        {
            Directory.CreateDirectory(directory);
            var finalPath = Path.Combine(directory, FileName);
            var tempPath = finalPath + ".tmp";

            File.WriteAllText(tempPath, JsonSerializer.Serialize(metadata, Options));
            File.Move(tempPath, finalPath, overwrite: true);
            return finalPath;
        }

        internal static string Iso(DateTimeOffset value) =>
            value.ToUniversalTime().ToString("yyyy-MM-dd'T'HH:mm:ss.fff'Z'",
                System.Globalization.CultureInfo.InvariantCulture);

        internal static string IsoLocal(DateTimeOffset value) =>
            value.ToString("yyyy-MM-dd'T'HH:mm:ss.fffzzz",
                System.Globalization.CultureInfo.InvariantCulture);
    }
}
