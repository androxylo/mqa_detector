// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Plain-English glossary of all detected audio defects, hard gates, and quality metrics.
//!
//! Shared across the Command-Line Interface (CLI) help, Model Context Protocol (MCP) server
//! instructions/tool schemas, and unit tests so every abbreviation is consistently expanded
//! in full words without requiring audio-engineering domain knowledge.

/// Plain-English description of a single audio defect detector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefectDoc {
    /// Internal detector identifier stored in the database and used as a filter value.
    pub id: &'static str,
    /// Scoring category or hard-gate classification.
    pub category: &'static str,
    /// Full expanded name in plain English (with abbreviation in parentheses when applicable).
    pub full_name: &'static str,
    /// Beginner-friendly explanation requiring no audio-engineering domain knowledge.
    pub plain_english: &'static str,
}

/// Plain-English description of a single numeric audio quality metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricDoc {
    /// Internal metric key stored in the database.
    pub id: &'static str,
    /// Full expanded name in plain English.
    pub full_name: &'static str,
    /// Beginner-friendly explanation of what the number means.
    pub plain_english: &'static str,
}

/// Complete catalog of all 27 audio defect detectors with every abbreviation expanded in full words.
pub const DEFECT_GLOSSARY: &[DefectDoc] = &[
    // --- Hard-Gate / Severe Defects (automatic Grade F, score capped at 39.9/100) ---
    DefectDoc {
        id: "integrity_error",
        category: "Hard Gate (Automatic Grade F)",
        full_name: "File Integrity Error",
        plain_english: "Corrupt, truncated, or unreadable Free Lossless Audio Codec (FLAC) file, or decoded audio does not match its embedded Message-Digest 5 (MD5) checksum.",
    },
    DefectDoc {
        id: "dts_bitstream",
        category: "Hard Gate (Automatic Grade F)",
        full_name: "Digital Theater Systems (DTS) Bitstream Disguised as Stereo Audio",
        plain_english: "Compressed multi-channel Digital Theater Systems surround data hidden inside a normal stereo Pulse-Code Modulation (PCM) track; plays as loud static noise without a dedicated surround decoder.",
    },
    DefectDoc {
        id: "iec61937_bitstream",
        category: "Hard Gate (Automatic Grade F)",
        full_name: "International Electrotechnical Commission (IEC) 61937 Compressed Surround Bitstream",
        plain_english: "Compressed home-theater surround audio (such as Dolby Digital Audio Coding 3 [AC-3] or Enhanced AC-3) packed in a Sony/Philips Digital Interface (S/PDIF) stream inside a stereo file; plays as loud static noise on standard players.",
    },
    DefectDoc {
        id: "polarity_inverted",
        category: "Hard Gate (Automatic Grade F)",
        full_name: "Polarity-Inverted Channel (Out of Phase)",
        plain_english: "One stereo channel (left or right) is flipped upside-down relative to the other, causing a hollow sound and severe bass cancellation.",
    },
    DefectDoc {
        id: "silent_channel",
        category: "Hard Gate (Automatic Grade F)",
        full_name: "Silent Stereo Channel",
        plain_english: "One stereo channel is completely silent or dead while the other plays normally.",
    },
    DefectDoc {
        id: "lossy_origin",
        category: "Hard Gate (Automatic Grade F when positive; gate name: confirmed_lossy)",
        full_name: "Lossy Compression Origin (Transcoded from Lossy Audio)",
        plain_english: "Audio previously compressed with a lossy format such as Moving Picture Experts Group Audio Layer III (MP3) or Advanced Audio Coding (AAC) and re-saved as lossless, leaving a sharp high-frequency cutoff or per-frame Modified Discrete Cosine Transform (MDCT) high-frequency dropouts.",
    },
    // --- Source Authenticity Defects ---
    DefectDoc {
        id: "mqa_signal",
        category: "Source Authenticity",
        full_name: "Master Quality Authenticated (MQA) Encoded Signal",
        plain_english: "Proprietary lossy audio folding embedded inside the lowest bits of a lossless file; alters the original audio and requires licensed decoding hardware or software to unfold.",
    },
    DefectDoc {
        id: "mqa_tag",
        category: "Source Authenticity",
        full_name: "Master Quality Authenticated (MQA) Metadata Tag",
        plain_english: "File metadata tags label the track as Master Quality Authenticated (sometimes left behind in tags even when no encoded signal is present).",
    },
    DefectDoc {
        id: "fake_hires",
        category: "Source Authenticity",
        full_name: "Fake High-Resolution Audio",
        plain_english: "High sample-rate file (such as 88.2, 96, or 192 kilohertz) that contains no real musical content above standard Compact Disc (CD) frequency limits (22.05 kilohertz), indicating an upsampled standard-resolution source.",
    },
    DefectDoc {
        id: "fake_24bit",
        category: "Source Authenticity",
        full_name: "Fake 24-Bit Audio (Zero-Padded 16-Bit)",
        plain_english: "Audio stored in a 24-bit container where the lowest 8 bits are always zero, providing only 16-bit Compact Disc (CD) precision while wasting storage space.",
    },
    DefectDoc {
        id: "hdcd",
        category: "Source Authenticity",
        full_name: "High Definition Compatible Digital (HDCD) Encoding",
        plain_english: "Proprietary 20-bit encoding hidden inside a 16-bit Compact Disc (CD) audio stream; without a compatible decoder, playback can be quieter or clip loud peaks (Peak Extend).",
    },
    DefectDoc {
        id: "dsd_ultrasonic",
        category: "Source Authenticity (Informational, no penalty)",
        full_name: "Direct Stream Digital (DSD) Ultrasonic Quantization Noise",
        plain_english: "Elevated ultrasonic noise above 36 to 45 kilohertz typical of transfers from Direct Stream Digital (Super Audio Compact Disc [SACD]) masters or certain Analog-to-Digital Converters (ADCs); reported for information only.",
    },
    // --- Dynamics & Loudness Defects ---
    DefectDoc {
        id: "loudness_war",
        category: "Dynamics & Loudness",
        full_name: "Loudness War Compression (Over-Compressed Dynamics)",
        plain_english: "Heavy dynamic-range compression and brickwall limiting that crushes the contrast between quiet and loud musical passages, making audio sound flat and fatiguing.",
    },
    // --- Mastering Defects ---
    DefectDoc {
        id: "clipping",
        category: "Mastering Defects",
        full_name: "Digital Clipping (Flat-Topped Peaks)",
        plain_english: "Audio peaks hit the maximum digital ceiling (0 decibels relative to full scale) and get chopped flat across consecutive samples, causing audible harsh distortion.",
    },
    DefectDoc {
        id: "intersample_overs",
        category: "Mastering Defects",
        full_name: "Inter-Sample Overs (True Peak Overload)",
        plain_english: "Peaks exceed 0 decibels True Peak (dBTP) when reconstructed into a continuous analog wave between digital samples, which can distort inside Digital-to-Analog Converters (DACs).",
    },
    DefectDoc {
        id: "broadcast_processed",
        category: "Mastering Defects",
        full_name: "Radio / Broadcast Audio Processing",
        plain_english: "Audio captured from or processed for Frequency Modulation (FM) radio broadcast (such as a 15-kilohertz low-pass filter, a 19-kilohertz stereo pilot tone, or collapsed high-frequency stereo separation).",
    },
    DefectDoc {
        id: "pre_emphasis",
        category: "Mastering Defects",
        full_name: "Compact Disc (CD) Pre-Emphasis",
        plain_english: "Early Compact Disc treble boost applied during mastering that requires a matching de-emphasis filter during playback; without it, the track sounds unnaturally bright and harsh.",
    },
    DefectDoc {
        id: "dc_offset",
        category: "Mastering Defects",
        full_name: "Direct Current (DC) Offset",
        plain_english: "Constant positive or negative shift in the audio waveform away from zero center, wasting loudness headroom and risking audible clicks or pops at track boundaries.",
    },
    DefectDoc {
        id: "audio_glitch",
        category: "Mastering Defects",
        full_name: "Digital Dropouts, Stuck Compact Disc Sectors, and Impulsive Glitches",
        plain_english: "Mid-track silence dropouts lasting at least 2 milliseconds, repeated identical 588-sample Compact Disc Digital Audio (CD-DA) read sectors, or sharp single-sample clicks/spikes indicative of ripping or transfer errors.",
    },
    DefectDoc {
        id: "encoder_provenance",
        category: "Source Authenticity (Informational, no penalty)",
        full_name: "Encoder Vendor String and Ripping Provenance",
        plain_english: "Records which software encoded the Free Lossless Audio Codec (FLAC) file (such as reference libFLAC, FFmpeg Lavf, X Lossless Decoder [XLD], dBpoweramp, or CUETools) and whether a sibling ripping cue sheet (.cue) or extraction log (.log from Exact Audio Copy [EAC], XLD, CUETools, Whipper, or dBpoweramp) sits next to the track.",
    },
    DefectDoc {
        id: "accuraterip",
        category: "Source Authenticity (Informational unless recorded checksum contradicts audio)",
        full_name: "AccurateRip and CUETools Database (CTDB) Compact Disc Verification",
        plain_english: "Computes offline AccurateRip version 1 and version 2 Cyclic Redundancy Check (CRC) checksums for Compact Disc Digital Audio (CD-DA) tracks (44.1 kilohertz, 16-bit, 2-channel), derives the AccurateRip disc identifier from any embedded cue sheet table of contents, and flags audio that contradicts its own recorded AccurateRip checksum tag.",
    },
    // --- Channel & Stereo Image Defects ---
    DefectDoc {
        id: "multichannel",
        category: "Channel & Stereo Image",
        full_name: "Multichannel Surround Audio",
        plain_english: "File contains more than 2 audio channels (such as 5.1 or 7.1 surround sound) rather than standard 2-channel stereo.",
    },
    DefectDoc {
        id: "dual_mono",
        category: "Channel & Stereo Image",
        full_name: "Dual Mono (Identical Left and Right Channels)",
        plain_english: "Stereo file whose left and right channels carry identical mono audio with no real stereo separation.",
    },
    DefectDoc {
        id: "pseudo_stereo",
        category: "Channel & Stereo Image",
        full_name: "Pseudo-Stereo (Electronically Simulated Stereo)",
        plain_english: "Artificial stereo synthesized from a mono recording by delaying one channel or using phase and frequency shifts.",
    },
    DefectDoc {
        id: "matrix_surround",
        category: "Channel & Stereo Image",
        full_name: "Matrix-Encoded Surround Sound",
        plain_english: "Surround sound folded into 2 stereo channels (such as Dolby Pro Logic Left-total / Right-total [Lt/Rt]) using out-of-phase cues.",
    },
    DefectDoc {
        id: "atmos_downmix",
        category: "Channel & Stereo Image",
        full_name: "Dolby Atmos / Spatial Audio Downmix",
        plain_english: "File metadata indicates a stereo fold-down from a Dolby Atmos or spatial surround mix rather than a dedicated stereo master.",
    },
    DefectDoc {
        id: "channel_imbalance",
        category: "Channel & Stereo Image",
        full_name: "Left/Right Channel Volume Imbalance",
        plain_english: "Noticeable loudness mismatch between the left and right stereo channels.",
    },
];

/// Plain-English glossary of the primary numeric audio quality metrics.
pub const METRIC_GLOSSARY: &[MetricDoc] = &[
    MetricDoc {
        id: "dr",
        full_name: "Dynamic Range (DR)",
        plain_english: "Contrast in decibels (dB) between quiet and loud passages (higher is more natural and less compressed; 12 or higher is very dynamic, below 7 is heavily compressed).",
    },
    MetricDoc {
        id: "lufs_i",
        full_name: "Integrated Loudness in Loudness Units relative to Full Scale (LUFS)",
        plain_english: "Perceived average loudness across the entire track using the European Broadcasting Union Recommendation 128 (EBU R128) standard (more negative values such as -18 to -14 indicate natural uncrushed mastering).",
    },
    MetricDoc {
        id: "lra",
        full_name: "Loudness Range (LRA)",
        plain_english: "Spread in Loudness Units (LU) between the softest and loudest sections of a track.",
    },
    MetricDoc {
        id: "plr",
        full_name: "Peak-to-Loudness Ratio (PLR)",
        plain_english: "Headroom in decibels (dB) between the track's True Peak and its average integrated loudness.",
    },
    MetricDoc {
        id: "true_peak_dbtp",
        full_name: "True Peak in decibels True Peak (dBTP)",
        plain_english: "Highest reconstructed analog peak level measured with International Telecommunication Union Radiocommunication Sector BS.1770-4 (ITU-R BS.1770-4) oversampling; values above 0.0 can clip in playback hardware.",
    },
    MetricDoc {
        id: "sample_peak_dbfs",
        full_name: "Sample Peak in decibels relative to Full Scale (dBFS)",
        plain_english: "Loudest individual digital sample in the file, where 0.0 is the absolute digital maximum.",
    },
    MetricDoc {
        id: "crest_factor_db",
        full_name: "Crest Factor in decibels (dB)",
        plain_english: "Ratio between peak level and average Root Mean Square (RMS) loudness; higher values indicate punchier, less squashed transients.",
    },
    MetricDoc {
        id: "clipped_pct",
        full_name: "Clipped Samples Percentage",
        plain_english: "Percentage of digital samples flat-topped at maximum scale (0.0% is ideal).",
    },
    MetricDoc {
        id: "limiter_pct_01db",
        full_name: "Brickwall Limiter Activity Percentage (within 0.1 decibels of ceiling)",
        plain_english: "Percentage of samples pinned near the maximum ceiling by a loudness limiter.",
    },
    MetricDoc {
        id: "corr_mean",
        full_name: "Mean Left/Right Stereo Phase Correlation",
        plain_english: "Average phase agreement between left and right channels from -1.0 (inverted polarity) through 0.0 (wide/independent stereo) to +1.0 (identical mono).",
    },
    MetricDoc {
        id: "side_mid_db",
        full_name: "Side-to-Mid Stereo Width Ratio in decibels (dB)",
        plain_english: "Balance between stereo difference (Side) and center (Mid) energy; very negative values mean narrow or mono sound, positive values suggest out-of-phase or matrix surround audio.",
    },
    MetricDoc {
        id: "lr_balance_db",
        full_name: "Left/Right Channel Balance in decibels (dB)",
        plain_english: "Average volume difference between the left and right channels (0.0 decibels is centered).",
    },
    MetricDoc {
        id: "effective_bandwidth_hz",
        full_name: "Effective Audio Bandwidth in hertz (Hz)",
        plain_english: "Highest audio frequency containing real musical energy (22,050 hertz is standard Compact Disc full bandwidth).",
    },
    MetricDoc {
        id: "effective_bits",
        full_name: "Effective Bit Depth (bits)",
        plain_english: "Actual active bit resolution carried by the audio samples (detects 16-bit audio padded inside a 24-bit file).",
    },
    MetricDoc {
        id: "mdct_hf_dead85_pct",
        full_name: "Modified Discrete Cosine Transform (MDCT) High-Frequency Dropout Percentage",
        plain_english: "Percentage of short audio frames with dead high-frequency bands above 18 kilohertz, a fingerprint of lossy Advanced Audio Coding (AAC) or MP3 transcodes.",
    },
    MetricDoc {
        id: "frame_grid_sparsity",
        full_name: "Lossy Codec Frame-Grid Quantization Sparsity",
        plain_english: "Fraction of near-zero high-frequency (12 to 20.5 kilohertz) Modified Discrete Cosine Transform (MDCT) bins aligned strictly to Moving Picture Experts Group Audio Layer III (MP3, 576 samples) or Advanced Audio Coding (AAC, 1024 samples) frame boundaries.",
    },
    MetricDoc {
        id: "sfb21_toggle_pct",
        full_name: "Scalefactor Band 21 (Above 16 Kilohertz) Frame Toggling Percentage",
        plain_english: "Percentage of consecutive codec-aligned frames where energy above 16 kilohertz (Scalefactor Band 21) jumps sharply on and off, a common fingerprint of lossy compression.",
    },
    MetricDoc {
        id: "glitch_zero_dropouts",
        full_name: "Mid-Track Exact-Zero Digital Dropout Count",
        plain_english: "Number of sudden mid-track runs of exact digital silence lasting 2 to 500 milliseconds surrounded by active audio.",
    },
    MetricDoc {
        id: "glitch_stuck_sectors",
        full_name: "Stuck Compact Disc Read Sector Repeat Count",
        plain_english: "Number of consecutive identical non-silent 588-sample Compact Disc Digital Audio (CD-DA) sectors caused by a stuck optical drive read error.",
    },
];

/// Look up a defect detector's plain-English documentation by its identifier.
pub fn describe_detector(id: &str) -> Option<&'static DefectDoc> {
    DEFECT_GLOSSARY.iter().find(|d| d.id == id)
}

/// Look up a metric's plain-English documentation by its identifier.
pub fn describe_metric(id: &str) -> Option<&'static MetricDoc> {
    METRIC_GLOSSARY.iter().find(|m| m.id == id)
}

/// Plain-English defect glossary formatted for CLI `--help` (`after_long_help`).
pub const CLI_DEFECT_GLOSSARY: &str = "\
DETECTED AUDIO DEFECTS (PLAIN-ENGLISH GUIDE — NO AUDIO DOMAIN KNOWLEDGE REQUIRED):

  Severe Defects / Hard Gates (automatic Grade F, score capped at 39.9/100):
    integrity_error      File Integrity Error: corrupt, truncated, or unreadable Free Lossless
                         Audio Codec (FLAC) stream, or audio fails Message-Digest 5 (MD5) check.
    dts_bitstream        Digital Theater Systems (DTS) Bitstream in Stereo: compressed surround
                         data disguised as stereo Pulse-Code Modulation (PCM); plays as loud static.
    iec61937_bitstream   International Electrotechnical Commission (IEC) 61937 Bitstream:
                         compressed surround audio (such as Dolby Digital Audio Coding 3 [AC-3])
                         in a Sony/Philips Digital Interface (S/PDIF) stream; plays as loud static.
    polarity_inverted    Polarity-Inverted Channel (Out of Phase): one stereo channel is flipped
                         upside-down relative to the other, causing hollow sound and bass loss.
    silent_channel       Silent Stereo Channel: left or right channel is completely silent/dead.
    lossy_origin         Lossy Compression Origin (hard gate: confirmed_lossy): audio previously
                         compressed with a lossy format such as Moving Picture Experts Group Audio
                         Layer III (MP3) or Advanced Audio Coding (AAC) and re-saved as lossless,
                         leaving a sharp frequency cutoff or Modified Discrete Cosine Transform
                         (MDCT) high-frequency dropouts.

  Source Authenticity Defects:
    mqa_signal           Master Quality Authenticated (MQA) Signal: proprietary lossy folding
                         embedded in the lowest audio bits; alters original audio without a decoder.
    mqa_tag              Master Quality Authenticated (MQA) Metadata Tag: file metadata claims
                         Master Quality Authenticated encoding (even if no signal is present).
    fake_hires           Fake High-Resolution Audio: high sample-rate file (88.2/96/192 kilohertz)
                         with no real musical energy above Compact Disc (CD) limits (22.05 kHz).
    fake_24bit           Fake 24-Bit Audio: 24-bit container whose lowest 8 bits are always zero,
                         storing only 16-bit Compact Disc (CD) precision.
    hdcd                 High Definition Compatible Digital (HDCD): proprietary 20-bit encoding
                         hidden in a 16-bit stream; sounds quieter or clips peaks without a decoder.
    dsd_ultrasonic       Direct Stream Digital (DSD) Ultrasonic Noise (informational, no penalty):
                         elevated noise above 36-45 kilohertz typical of Super Audio Compact Disc
                         (SACD) / Direct Stream Digital or Analog-to-Digital Converter (ADC) masters.

  Dynamics & Loudness Defects:
    loudness_war         Loudness War Compression: heavy dynamic compression and brickwall limiting
                         that crushes the contrast between quiet and loud musical passages.

  Mastering Defects:
    clipping             Digital Clipping: audio peaks hit maximum digital volume (0 decibels
                         relative to full scale) and are chopped flat, causing harsh distortion.
    intersample_overs    Inter-Sample Overs (True Peak Overload): reconstructed analog peaks exceed
                         0 decibels True Peak (dBTP), risking distortion in Digital-to-Analog
                         Converters (DACs).
    broadcast_processed  Radio / Broadcast Audio Processing: Frequency Modulation (FM) radio
                         artifacts (15-kilohertz low-pass filter, 19-kilohertz stereo pilot tone,
                         or collapsed high-frequency stereo separation).
    pre_emphasis         Compact Disc (CD) Pre-Emphasis: early Compact Disc treble boost that
                         sounds unnaturally bright and harsh unless a de-emphasis filter is applied.
    dc_offset            Direct Current (DC) Offset: constant waveform shift away from zero center,
                         wasting headroom and risking clicks or pops between tracks.
    audio_glitch         Digital Dropouts, Stuck Compact Disc Sectors & Glitches: sudden mid-track
                         zero-silence dropouts (>=2 ms), repeated identical 588-sample Compact Disc
                         Digital Audio (CD-DA) read sectors, or sharp single-sample spikes.
    encoder_provenance   Encoder Vendor & Ripping Provenance (informational, no penalty): encoder
                         vendor string (reference libFLAC, FFmpeg Lavf, X Lossless Decoder [XLD],
                         dBpoweramp, CUETools) and sibling .cue / .log ripper logs (Exact Audio
                         Copy [EAC], XLD, CUETools, Whipper, dBpoweramp).
    accuraterip          AccurateRip / CUETools Database (CTDB) Verification: offline version 1 &
                         version 2 Cyclic Redundancy Check (CRC) checksums for Compact Disc Digital
                         Audio (CD-DA) tracks; flags mismatches against recorded AccurateRip tags.

  Channel & Stereo Image Defects:
    multichannel         Multichannel Surround Audio: more than 2 channels (e.g., 5.1/7.1 surround)
                         rather than standard 2-channel stereo.
    dual_mono            Dual Mono: left and right stereo channels carry identical mono audio.
    pseudo_stereo        Pseudo-Stereo: artificial stereo created from a mono recording via delay
                         or phase tricks.
    matrix_surround      Matrix-Encoded Surround Sound: surround channels folded into 2-channel
                         stereo (such as Dolby Pro Logic Left-total / Right-total [Lt/Rt]).
    atmos_downmix        Dolby Atmos / Spatial Audio Downmix: metadata shows a stereo fold-down
                         from a Dolby Atmos or spatial surround mix instead of a stereo master.
    channel_imbalance    Left/Right Channel Imbalance: noticeable volume mismatch between left and
                         right stereo channels.";

/// Plain-English defect AND audio metric glossary formatted for CLI `--help` (`after_long_help`).
pub const CLI_DEFECT_AND_METRIC_GLOSSARY: &str = "\
DETECTED AUDIO DEFECTS (PLAIN-ENGLISH GUIDE — NO AUDIO DOMAIN KNOWLEDGE REQUIRED):

  Severe Defects / Hard Gates (automatic Grade F, score capped at 39.9/100):
    integrity_error      File Integrity Error: corrupt, truncated, or unreadable Free Lossless
                         Audio Codec (FLAC) stream, or audio fails Message-Digest 5 (MD5) check.
    dts_bitstream        Digital Theater Systems (DTS) Bitstream in Stereo: compressed surround
                         data disguised as stereo Pulse-Code Modulation (PCM); plays as loud static.
    iec61937_bitstream   International Electrotechnical Commission (IEC) 61937 Bitstream:
                         compressed surround audio (such as Dolby Digital Audio Coding 3 [AC-3])
                         in a Sony/Philips Digital Interface (S/PDIF) stream; plays as loud static.
    polarity_inverted    Polarity-Inverted Channel (Out of Phase): one stereo channel is flipped
                         upside-down relative to the other, causing hollow sound and bass loss.
    silent_channel       Silent Stereo Channel: left or right channel is completely silent/dead.
    lossy_origin         Lossy Compression Origin (hard gate: confirmed_lossy): audio previously
                         compressed with a lossy format such as Moving Picture Experts Group Audio
                         Layer III (MP3) or Advanced Audio Coding (AAC) and re-saved as lossless,
                         leaving a sharp frequency cutoff or Modified Discrete Cosine Transform
                         (MDCT) high-frequency dropouts.

  Source Authenticity Defects:
    mqa_signal           Master Quality Authenticated (MQA) Signal: proprietary lossy folding
                         embedded in the lowest audio bits; alters original audio without a decoder.
    mqa_tag              Master Quality Authenticated (MQA) Metadata Tag: file metadata claims
                         Master Quality Authenticated encoding (even if no signal is present).
    fake_hires           Fake High-Resolution Audio: high sample-rate file (88.2/96/192 kilohertz)
                         with no real musical energy above Compact Disc (CD) limits (22.05 kHz).
    fake_24bit           Fake 24-Bit Audio: 24-bit container whose lowest 8 bits are always zero,
                         storing only 16-bit Compact Disc (CD) precision.
    hdcd                 High Definition Compatible Digital (HDCD): proprietary 20-bit encoding
                         hidden in a 16-bit stream; sounds quieter or clips peaks without a decoder.
    dsd_ultrasonic       Direct Stream Digital (DSD) Ultrasonic Noise (informational, no penalty):
                         elevated noise above 36-45 kilohertz typical of Super Audio Compact Disc
                         (SACD) / Direct Stream Digital or Analog-to-Digital Converter (ADC) masters.

  Dynamics & Loudness Defects:
    loudness_war         Loudness War Compression: heavy dynamic compression and brickwall limiting
                         that crushes the contrast between quiet and loud musical passages.

  Mastering Defects:
    clipping             Digital Clipping: audio peaks hit maximum digital volume (0 decibels
                         relative to full scale) and are chopped flat, causing harsh distortion.
    intersample_overs    Inter-Sample Overs (True Peak Overload): reconstructed analog peaks exceed
                         0 decibels True Peak (dBTP), risking distortion in Digital-to-Analog
                         Converters (DACs).
    broadcast_processed  Radio / Broadcast Audio Processing: Frequency Modulation (FM) radio
                         artifacts (15-kilohertz low-pass filter, 19-kilohertz stereo pilot tone,
                         or collapsed high-frequency stereo separation).
    pre_emphasis         Compact Disc (CD) Pre-Emphasis: early Compact Disc treble boost that
                         sounds unnaturally bright and harsh unless a de-emphasis filter is applied.
    dc_offset            Direct Current (DC) Offset: constant waveform shift away from zero center,
                         wasting headroom and risking clicks or pops between tracks.
    audio_glitch         Digital Dropouts, Stuck Compact Disc Sectors & Glitches: sudden mid-track
                         zero-silence dropouts (>=2 ms), repeated identical 588-sample Compact Disc
                         Digital Audio (CD-DA) read sectors, or sharp single-sample spikes.
    encoder_provenance   Encoder Vendor & Ripping Provenance (informational, no penalty): encoder
                         vendor string (reference libFLAC, FFmpeg Lavf, X Lossless Decoder [XLD],
                         dBpoweramp, CUETools) and sibling .cue / .log ripper logs (Exact Audio
                         Copy [EAC], XLD, CUETools, Whipper, dBpoweramp).
    accuraterip          AccurateRip / CUETools Database (CTDB) Verification: offline version 1 &
                         version 2 Cyclic Redundancy Check (CRC) checksums for Compact Disc Digital
                         Audio (CD-DA) tracks; flags mismatches against recorded AccurateRip tags.

  Channel & Stereo Image Defects:
    multichannel         Multichannel Surround Audio: more than 2 channels (e.g., 5.1/7.1 surround)
                         rather than standard 2-channel stereo.
    dual_mono            Dual Mono: left and right stereo channels carry identical mono audio.
    pseudo_stereo        Pseudo-Stereo: artificial stereo created from a mono recording via delay
                         or phase tricks.
    matrix_surround      Matrix-Encoded Surround Sound: surround channels folded into 2-channel
                         stereo (such as Dolby Pro Logic Left-total / Right-total [Lt/Rt]).
    atmos_downmix        Dolby Atmos / Spatial Audio Downmix: metadata shows a stereo fold-down
                         from a Dolby Atmos or spatial surround mix instead of a stereo master.
    channel_imbalance    Left/Right Channel Imbalance: noticeable volume mismatch between left and
                         right stereo channels.

AUDIO QUALITY METRICS & ABBREVIATIONS:
    dr                      Dynamic Range (decibels): contrast between quiet and loud parts (higher is better).
    lufs_i                  Integrated Loudness (Loudness Units relative to Full Scale, European Broadcasting
                            Union Recommendation 128 [EBU R128]): perceived overall loudness.
    lra                     Loudness Range (Loudness Units): variation between quiet and loud sections.
    plr                     Peak-to-Loudness Ratio (decibels): headroom between True Peak and average loudness.
    true_peak_dbtp          True Peak (decibels True Peak, International Telecommunication Union BS.1770-4):
                            reconstructed analog peak level; values above 0.0 can distort in playback hardware.
    sample_peak_dbfs        Sample Peak (decibels relative to Full Scale): loudest individual digital sample.
    crest_factor_db         Crest Factor (decibels): peak-to-average Root Mean Square (RMS) punchiness.
    clipped_pct             Clipped Samples Percentage: share of flat-topped samples at full scale.
    limiter_pct_01db        Brickwall Limiter Activity: share of samples pinned within 0.1 decibels of ceiling.
    corr_mean               Mean Stereo Phase Correlation: -1.0 (inverted) to +1.0 (identical mono).
    side_mid_db             Side-to-Mid Ratio (decibels): stereo width vs center balance.
    lr_balance_db           Left/Right Balance (decibels): volume difference between left and right channels.
    effective_bandwidth_hz  Effective Audio Bandwidth (hertz): highest frequency with real musical energy.
    effective_bits          Effective Bit Depth (bits): real active precision (detects zero-padded 24-bit files).
    mdct_hf_dead85_pct      Modified Discrete Cosine Transform (MDCT) High-Frequency Dropout Percentage:
                            share of frames missing high frequencies above 18 kilohertz (lossy transcode sign).
    frame_grid_sparsity     Lossy Frame-Grid Quantization Sparsity: fraction of near-zero 12-20.5 kHz
                            MDCT bins aligned to MP3 (576-sample) or AAC (1024-sample) frame grids.
    sfb21_toggle_pct        Scalefactor Band 21 (>16 kHz) Frame Toggling Percentage: share of adjacent
                            frames toggling energy above 16 kilohertz sharply on and off.
    glitch_zero_dropouts    Mid-Track Digital Dropout Count: sudden exact-zero gaps (2-500 ms) in audio.
    glitch_stuck_sectors    Stuck Compact Disc Read Sector Count: repeated identical 588-sample sectors.";

/// Complete detector filter reference for MCP `tools/list` parameter schemas.
pub const MCP_DETECTOR_PARAM_HELP: &str = "\
Internal detector name to filter on (plain-English meanings — no audio domain knowledge required). \
Severe/Hard-Gate defects (automatic Grade F): \
'integrity_error' (File Integrity Error: corrupt/truncated Free Lossless Audio Codec [FLAC] or Message-Digest 5 [MD5] mismatch), \
'dts_bitstream' (Digital Theater Systems [DTS] surround bitstream disguised as stereo Pulse-Code Modulation [PCM]), \
'iec61937_bitstream' (International Electrotechnical Commission [IEC] 61937 compressed surround bitstream such as Dolby Digital Audio Coding 3 [AC-3]), \
'polarity_inverted' (Polarity-Inverted / out-of-phase stereo channel causing bass cancellation), \
'silent_channel' (Silent or dead left/right stereo channel), \
'lossy_origin' (Lossy Compression Origin: transcoded from Moving Picture Experts Group Audio Layer III [MP3] or Advanced Audio Coding [AAC] with cutoff or Modified Discrete Cosine Transform [MDCT] dropouts). \
Source Authenticity: \
'mqa_signal' (Master Quality Authenticated [MQA] lossy audio signal), \
'mqa_tag' (Master Quality Authenticated [MQA] metadata tag), \
'fake_hires' (Fake High-Resolution audio upsampled from Compact Disc [CD] 22.05 kilohertz bandwidth), \
'fake_24bit' (Fake 24-Bit audio: zero-padded 16-bit Compact Disc precision), \
'hdcd' (High Definition Compatible Digital [HDCD] undecoded 20-bit-in-16-bit encoding), \
'dsd_ultrasonic' (Direct Stream Digital [DSD] / Super Audio Compact Disc [SACD] ultrasonic quantization noise above 36-45 kilohertz; informational). \
Dynamics & Mastering: \
'loudness_war' (Loudness War over-compressed dynamic range), \
'clipping' (Digital Clipping: flat-topped distorted peaks at 0 decibels relative to full scale), \
'intersample_overs' (Inter-Sample Overs: reconstructed analog True Peak exceeding 0 decibels True Peak [dBTP] in Digital-to-Analog Converters [DACs]), \
'broadcast_processed' (Frequency Modulation [FM] radio broadcast processing: 15-kilohertz low-pass filter or 19-kilohertz stereo pilot tone), \
'pre_emphasis' (Compact Disc [CD] Pre-Emphasis treble boost requiring de-emphasis on playback), \
'dc_offset' (Direct Current [DC] Offset: constant waveform shift from zero center), \
'audio_glitch' (Digital Dropouts, Stuck 588-sample Compact Disc Digital Audio [CD-DA] Sectors, or single-sample impulsive glitches), \
'encoder_provenance' (Encoder vendor string and sibling ripping log/cue provenance; informational, no penalty), \
'accuraterip' (AccurateRip version 1/2 Cyclic Redundancy Check [CRC] and CUETools Database [CTDB] Compact Disc verification; flags recorded checksum mismatches). \
Channel & Stereo Image: \
'multichannel' (Multichannel surround audio with more than 2 channels), \
'dual_mono' (Dual Mono: identical audio in left and right stereo channels), \
'pseudo_stereo' (Pseudo-Stereo: electronically simulated stereo from mono), \
'matrix_surround' (Matrix-Encoded Surround Sound such as Dolby Pro Logic Left-total/Right-total [Lt/Rt]), \
'atmos_downmix' (Dolby Atmos / spatial surround stereo fold-down), \
'channel_imbalance' (Left/Right channel volume mismatch).";

/// Server-level instructions returned in MCP `initialize` (`result.instructions`).
pub fn mcp_server_instructions() -> String {
    format!(
        "mqa-detector is a strictly read-only Free Lossless Audio Codec (FLAC) audio quality scanner \
and Model Context Protocol (MCP) query server. It never modifies audio files or the SQLite database.\n\n\
When presenting findings to users, expand technical abbreviations into plain English so no audio-engineering \
domain knowledge is required. Quality scores run 0 to 100 (Grades A >= 85, B >= 70, C >= 55, D >= 40, F < 40 \
or any severe hard-gate defect capped at 39.9).\n\n\
{CLI_DEFECT_AND_METRIC_GLOSSARY}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glossary_covers_all_24_detectors_and_expands_key_abbreviations() {
        let expected_ids = [
            "integrity_error",
            "dts_bitstream",
            "iec61937_bitstream",
            "polarity_inverted",
            "silent_channel",
            "lossy_origin",
            "mqa_signal",
            "mqa_tag",
            "fake_hires",
            "fake_24bit",
            "hdcd",
            "dsd_ultrasonic",
            "loudness_war",
            "clipping",
            "intersample_overs",
            "broadcast_processed",
            "pre_emphasis",
            "dc_offset",
            "audio_glitch",
            "encoder_provenance",
            "accuraterip",
            "multichannel",
            "dual_mono",
            "pseudo_stereo",
            "matrix_surround",
            "atmos_downmix",
            "channel_imbalance",
        ];
        assert_eq!(DEFECT_GLOSSARY.len(), expected_ids.len());
        for id in expected_ids {
            assert!(
                describe_detector(id).is_some(),
                "missing glossary entry for detector '{id}'"
            );
            assert!(
                CLI_DEFECT_AND_METRIC_GLOSSARY.contains(id),
                "CLI glossary missing detector '{id}'"
            );
            assert!(
                MCP_DETECTOR_PARAM_HELP.contains(id),
                "MCP detector help missing detector '{id}'"
            );
        }

        // Verify key domain abbreviations are spelled out in full words in both CLI & MCP help
        let required_expansions = [
            "Free Lossless Audio Codec",
            "Pulse-Code Modulation",
            "Master Quality Authenticated",
            "Digital Theater Systems",
            "International Electrotechnical Commission",
            "High Definition Compatible Digital",
            "Direct Stream Digital",
            "Direct Current",
            "Dynamic Range",
            "Loudness Units relative to Full Scale",
            "Loudness Range",
            "Peak-to-Loudness Ratio",
            "decibels True Peak",
            "Frequency Modulation",
            "Advanced Audio Coding",
            "Modified Discrete Cosine Transform",
            "Compact Disc",
            "Digital-to-Analog Converter",
            "Cyclic Redundancy Check",
            "Exact Audio Copy",
            "X Lossless Decoder",
            "CUETools Database",
            "Scalefactor Band 21",
        ];
        let normalize_ws = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let cli_norm = normalize_ws(CLI_DEFECT_AND_METRIC_GLOSSARY);
        let mcp_norm = normalize_ws(&mcp_server_instructions());
        for phrase in required_expansions {
            assert!(
                cli_norm.contains(phrase),
                "CLI help missing full expansion '{phrase}'"
            );
            assert!(
                mcp_norm.contains(phrase),
                "MCP instructions missing full expansion '{phrase}'"
            );
        }
    }
}
