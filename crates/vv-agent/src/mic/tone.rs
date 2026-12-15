//! 测试用的合成音源：按真实时间每 20 毫秒交给 [`MicInput`] 一帧测试音（音量起伏的正弦波，见
//! [`super::pcm::voice_frame`]），代替真麦克风。只用于验证，界面上不出现。

use std::time::Duration;

use super::pcm::voice_frame;
use super::{FRAME, MicInput};

/// 发 `secs` 秒 `hz` 赫兹的测试音（幅度 `amp`，0～1），返回交进去的帧数。
pub async fn play_tone(input: &MicInput, hz: f64, amp: f64, secs: f64) -> u64 {
    let frames = (secs * 1000.0 / FRAME.as_millis() as f64).round() as u64;
    let mut iv = tokio::time::interval(FRAME);
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let mut phase = 0u64;
    for _ in 0..frames {
        iv.tick().await;
        input.push_i16(&voice_frame(hz, amp, &mut phase));
    }
    // 让最后一帧有时间送出去。
    tokio::time::sleep(Duration::from_millis(5)).await;
    frames
}
