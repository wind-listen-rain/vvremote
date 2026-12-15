//! 被控端：在本机的播放设备里认出“虚拟线缆”。
//!
//! 规则（不分大小写的子串，按顺序，先认出哪个用哪个）：
//!
//! 1. `CABLE Input`（VB-CABLE 的播放端；别的程序选它的另一头 “CABLE Output” 当麦克风）；
//! 2. `Steam Streaming Microphone`（装了 Steam 的电脑上有）；
//! 3. `BlackHole 2ch`（Mac）。
//!
//! 用户在设置里手动填了设备名时只认那个（同样是不分大小写的子串），认不出就是“没有设备”。
//! **绝不退回到默认扬声器**：认不出就是用不了。

/// 自动识别的设备名（按优先顺序）。
pub const KNOWN_CABLES: [&str; 3] = ["CABLE Input", "Steam Streaming Microphone", "BlackHole 2ch"];

fn contains_ci(hay: &str, needle: &str) -> bool {
    hay.to_lowercase().contains(&needle.to_lowercase())
}

/// 在播放设备名 `outputs` 里挑出虚拟线缆，返回下标。`manual` 是设置里手动填的设备名（空白算没填）。
pub fn pick_cable(outputs: &[String], manual: Option<&str>) -> Option<usize> {
    if let Some(m) = manual.map(str::trim).filter(|m| !m.is_empty()) {
        return outputs.iter().position(|o| contains_ci(o, m));
    }
    KNOWN_CABLES
        .iter()
        .find_map(|k| outputs.iter().position(|o| contains_ci(o, k)))
}

/// 认出来的设备是不是同时是系统的默认播放设备（那样电脑的所有声音都会进到这个“麦克风”里）。
pub fn is_default_output(picked: &str, default_output: Option<&str>) -> bool {
    default_output.is_some_and(|d| d.trim() == picked.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn picks_known_cables_in_order() {
        let outs = v(&[
            "扬声器 (Realtek(R) Audio)",
            "BlackHole 2ch",
            "Steam Streaming Microphone",
            "CABLE Input (VB-Audio Virtual Cable)",
        ]);
        assert_eq!(pick_cable(&outs, None), Some(3));
        assert_eq!(pick_cable(&outs[..3], None), Some(2));
        assert_eq!(pick_cable(&outs[..2], None), Some(1));
        // 不分大小写。
        assert_eq!(pick_cable(&v(&["cable input (vb-audio)"]), None), Some(0));
        assert_eq!(pick_cable(&v(&["BLACKHOLE 2CH"]), None), Some(0));
        // 只有扬声器、或者只有 16 声道的 BlackHole：没有设备（绝不退回默认扬声器）。
        assert_eq!(pick_cable(&outs[..1], None), None);
        assert_eq!(
            pick_cable(&v(&["BlackHole 16ch", "MacBook Air扬声器"]), None),
            None
        );
        assert_eq!(pick_cable(&[], None), None);
        // “CABLE Output”是录音端，不该出现在播放设备里；万一出现也不认。
        assert_eq!(
            pick_cable(&v(&["CABLE Output (VB-Audio Virtual Cable)"]), None),
            None
        );
    }

    #[test]
    fn manual_name_overrides() {
        let outs = v(&[
            "CABLE Input (VB-Audio Virtual Cable)",
            "Voicemeeter Input (VB-Audio)",
        ]);
        assert_eq!(pick_cable(&outs, Some("voicemeeter")), Some(1));
        // 手动填了但认不出：没有设备，不退回自动识别。
        assert_eq!(pick_cable(&outs, Some("不存在的设备")), None);
        // 空白算没填。
        assert_eq!(pick_cable(&outs, Some("  ")), Some(0));
    }

    #[test]
    fn default_output_warning() {
        assert!(is_default_output(
            "CABLE Input (VB-Audio Virtual Cable)",
            Some("CABLE Input (VB-Audio Virtual Cable)")
        ));
        assert!(!is_default_output(
            "CABLE Input (VB-Audio Virtual Cable)",
            Some("扬声器 (Realtek(R) Audio)")
        ));
        assert!(!is_default_output("BlackHole 2ch", None));
    }
}
