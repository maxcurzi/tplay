//! What people call the codecs, for messages.

/// The video codec that a file calls `codec`.
pub(crate) fn video_codec_name(codec: &str) -> String {
    let name = match codec {
        "V_VP8" | "vp08" | "VP80" => "VP8",
        "V_MPEG1" => "MPEG-1",
        "V_MPEG2" | "mp2v" | "m2v1" | "hdv2" | "hdv3" | "xdvc" => "MPEG-2",
        "mp4v" | "XVID" | "DIVX" | "DX50" | "FMP4" => "MPEG-4",
        "MP42" | "MP43" | "DIV3" | "3IV1" => "MS-MPEG-4",
        "WMV1" | "WMV2" | "WMV3" | "WVC1" | "vc-1" => "Windows Media",
        "s263" | "h263" | "H263" => "H.263",
        "V_THEORA" => "Theora",
        "V_PRORES" | "apch" | "apcn" | "apcs" | "apco" | "ap4h" | "ap4x" => "ProRes",
        "AVdn" | "AVdh" => "DNxHD",
        "CFHD" => "CineForm",
        "Hap1" | "Hap5" | "HapY" | "HapM" => "Hap",
        "V_FFV1" | "FFV1" => "FFV1",
        "V_DIRAC" | "drac" => "Dirac",
        "SVQ1" | "SVQ3" => "Sorenson",
        "rle " => "Animation",
        "png " => "PNG",
        "raw " | "V_UNCOMPRESSED" => "raw",
        "jpeg" | "mjp2" | "MJ2C" => "JPEG 2000",
        "encv" => "encrypted",
        _ if codec.starts_with("V_MPEG4/ISO") => "MPEG-4",
        _ if codec.starts_with("V_MPEG4/MS") => "MS-MPEG-4",
        _ if codec.starts_with("V_REAL") => "RealVideo",
        _ => codec.strip_prefix("V_").unwrap_or(codec),
    };
    or_unknown(name)
}

/// The sound codec that a file calls `codec`.
pub(crate) fn sound_codec_name(codec: &str) -> String {
    let name = match codec {
        "A_AC3" | "ac-3" | "sac3" => "AC-3",
        "A_EAC3" | "ec-3" => "E-AC-3",
        "ac-4" => "AC-4",
        "A_TRUEHD" | "A_MLP" | "mlpa" => "TrueHD",
        "A_WAVPACK4" => "WavPack",
        "A_TTA1" => "True Audio",
        "A_QUICKTIME/QDM2" | "QDM2" => "QDesign",
        "samr" | "sawb" => "AMR",
        "enca" => "encrypted",
        _ if codec.starts_with("A_DTS") || codec.starts_with("dts") => "DTS",
        _ if codec.starts_with("A_REAL") => "RealAudio",
        _ => codec.strip_prefix("A_").unwrap_or(codec),
    };
    or_unknown(name)
}

fn or_unknown(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() || name.chars().any(|c| c.is_control() || !c.is_ascii()) {
        "this kind of".to_string()
    } else {
        name.to_string()
    }
}
