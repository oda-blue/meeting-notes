using System.Collections.Generic;
using System.Text.Json.Serialization;

namespace WindowsHelper.Models
{
    /// <summary>
    /// Meeting-recording RPC payloads and the status event, mirroring
    /// packages/types/src/schemas/meeting-recording.ts and the three
    /// meeting-recording method schemas.
    ///
    /// These are hand-written rather than quicktype-generated on purpose: the
    /// stream-status object appears inside four different payloads, and
    /// quicktype gives each repeated nested shape a disambiguating adjective
    /// (PurpleMic, FluffyMic, TentacledMic...) whose assignment moves whenever
    /// the generated schema list changes. Code written against those names
    /// would silently rebind on an unrelated edit.
    ///
    /// The contract is still enforced automatically: MeetingRecordingContractTests
    /// checks every type here against the JSON schemas emitted from the Zod
    /// definitions, so a rename or a new field on the TypeScript side fails the
    /// C# test run.
    /// </summary>
    public class MeetingRecordingStreamStatus
    {
        [JsonPropertyName("active")]
        public bool Active { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("receivingAudio")]
        public bool? ReceivingAudio { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("device")]
        public string? Device { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("sampleRate")]
        public long? SampleRate { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("channels")]
        public long? Channels { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("filePath")]
        public string? FilePath { get; set; }

        [JsonPropertyName("bytesWritten")]
        public long BytesWritten { get; set; }

        [JsonPropertyName("durationMs")]
        public long DurationMs { get; set; }

        [JsonPropertyName("paddedMs")]
        public long PaddedMs { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("error")]
        public string? Error { get; set; }

        [JsonPropertyName("reconnects")]
        public int Reconnects { get; set; }

        [JsonPropertyName("reconnecting")]
        public bool Reconnecting { get; set; }
    }

    /// <summary>A capture problem, reported rather than swallowed.</summary>
    public class MeetingRecordingIssue
    {
        /// <summary>"mic", "system" or "session".</summary>
        [JsonPropertyName("stream")]
        public string Stream { get; set; } = MeetingRecordingStreamKind.Session;

        /// <summary>Stable machine-readable token, e.g. "no-microphone".</summary>
        [JsonPropertyName("code")]
        public string Code { get; set; } = string.Empty;

        [JsonPropertyName("message")]
        public string Message { get; set; } = string.Empty;
    }

    /// <summary>
    /// Sentinels the desktop side can send instead of an endpoint name, so a
    /// preference survives a hardware change. Mirrors MEETING_AUDIO_DEVICE in
    /// packages/types/src/schemas/meeting-recording.ts.
    /// </summary>
    public static class MeetingAudioDeviceSelection
    {
        public const string Auto = "@auto";
        public const string Communications = "@communications";
        public const string Multimedia = "@multimedia";
        public const string Console = "@console";
    }

    /// <summary>One active endpoint, for the desktop side's device picker.</summary>
    public class AudioEndpointInfo
    {
        [JsonPropertyName("name")]
        public string Name { get; set; } = string.Empty;

        /// <summary>Windows' ordinary default (Multimedia role).</summary>
        [JsonPropertyName("isDefault")]
        public bool IsDefault { get; set; }

        /// <summary>Windows' "default communications device" — where call
        /// audio goes, and often a different device entirely.</summary>
        [JsonPropertyName("isDefaultCommunications")]
        public bool IsDefaultCommunications { get; set; }
    }

    public class ListAudioDevicesParams
    {
    }

    public class ListAudioDevicesResult
    {
        [JsonPropertyName("inputs")]
        public List<AudioEndpointInfo> Inputs { get; set; } = new();

        [JsonPropertyName("outputs")]
        public List<AudioEndpointInfo> Outputs { get; set; } = new();
    }

    /// <summary>Values of <see cref="MeetingRecordingIssue.Stream"/>.</summary>
    public static class MeetingRecordingStreamKind
    {
        public const string Mic = "mic";
        public const string System = "system";
        public const string Session = "session";
    }

    /// <summary>Values of <see cref="MeetingRecordingStatus.State"/>.</summary>
    public static class MeetingRecordingState
    {
        public const string Idle = "idle";
        public const string Recording = "recording";
        public const string Stopping = "stopping";
        public const string Stopped = "stopped";
        public const string Failed = "failed";
    }

    public class MeetingRecordingStatus
    {
        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("sessionId")]
        public string? SessionId { get; set; }

        /// <summary>Set when audio is coming out of an endpoint this session is
        /// not recording.</summary>
        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("unrecordedAudioDevice")]
        public string? UnrecordedAudioDevice { get; set; }

        [JsonPropertyName("state")]
        public string State { get; set; } = MeetingRecordingState.Idle;

        [JsonPropertyName("elapsedMs")]
        public long ElapsedMs { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("outputDirectory")]
        public string? OutputDirectory { get; set; }

        [JsonPropertyName("mic")]
        public MeetingRecordingStreamStatus Mic { get; set; } = new();

        [JsonPropertyName("system")]
        public MeetingRecordingStreamStatus System { get; set; } = new();

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("issues")]
        public List<MeetingRecordingIssue>? Issues { get; set; }
    }

    public class StartMeetingRecordingParams
    {
        [JsonPropertyName("sessionId")]
        public string SessionId { get; set; } = string.Empty;

        [JsonPropertyName("outputDirectory")]
        public string OutputDirectory { get; set; } = string.Empty;

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("microphoneNames")]
        public List<string>? MicrophoneNames { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("systemAudioDeviceNames")]
        public List<string>? SystemAudioDeviceNames { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("captureSystemAudio")]
        public bool? CaptureSystemAudio { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("targetSampleRate")]
        public long? TargetSampleRate { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("startedAt")]
        public string? StartedAt { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("appVersion")]
        public string? AppVersion { get; set; }
    }

    public class StartMeetingRecordingResult
    {
        [JsonPropertyName("success")]
        public bool Success { get; set; }

        [JsonPropertyName("sessionId")]
        public string SessionId { get; set; } = string.Empty;

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("message")]
        public string? Message { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("outputDirectory")]
        public string? OutputDirectory { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("metadataFile")]
        public string? MetadataFile { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("mic")]
        public MeetingRecordingStreamStatus? Mic { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("system")]
        public MeetingRecordingStreamStatus? System { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("issues")]
        public List<MeetingRecordingIssue>? Issues { get; set; }
    }

    public class StopMeetingRecordingParams
    {
        [JsonPropertyName("sessionId")]
        public string SessionId { get; set; } = string.Empty;
    }

    public class StopMeetingRecordingResult
    {
        [JsonPropertyName("success")]
        public bool Success { get; set; }

        [JsonPropertyName("sessionId")]
        public string SessionId { get; set; } = string.Empty;

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("message")]
        public string? Message { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("outputDirectory")]
        public string? OutputDirectory { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("metadataFile")]
        public string? MetadataFile { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("durationMs")]
        public long? DurationMs { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("mic")]
        public MeetingRecordingStreamStatus? Mic { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("system")]
        public MeetingRecordingStreamStatus? System { get; set; }

        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("issues")]
        public List<MeetingRecordingIssue>? Issues { get; set; }
    }

    public class GetMeetingRecordingStatusParams
    {
    }

    public class GetMeetingRecordingStatusResult
    {
        [JsonPropertyName("status")]
        public MeetingRecordingStatus Status { get; set; } = new();
    }

    /// <summary>
    /// The unsolicited heartbeat. Written straight to stdout as JSON rather
    /// than through the generated <see cref="HelperEvent"/> class, whose
    /// meeting-recording half carries the same unstable adjective-named nested
    /// types. The desktop side validates every line against HelperEventSchema,
    /// so the contract is checked where it is consumed.
    /// </summary>
    public class MeetingRecordingStatusEvent
    {
        [JsonPropertyName("type")]
        public string Type { get; set; } = "meetingRecordingStatus";

        [JsonPropertyName("status")]
        public MeetingRecordingStatus Status { get; set; } = new();

        /// <summary>ISO 8601 with offset, matching the other helper events.</summary>
        [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
        [JsonPropertyName("timestamp")]
        public string? Timestamp { get; set; }
    }
}
