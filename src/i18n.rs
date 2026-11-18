use std::borrow::Cow;

pub use airhand_lib::native_frontend::Lang;

pub fn is_zh(lang: Lang) -> bool {
    lang == Lang::Zh
}

/// Translate runtime messages which retain an underlying diagnostic detail.
/// The detail remains unchanged; only the actionable, user-facing prefix is
/// localized.
pub fn runtime_text<'a>(lang: Lang, text: &'a str) -> Cow<'a, str> {
    if is_zh(lang) {
        return Cow::Borrowed(text);
    }
    const EXACT: &[(&str, &str)] = &[
        ("正在连接中转服务器", "Connecting to the relay server"),
        ("中转服务器已连接", "Relay server connected"),
        (
            "服务器已恢复，准备重新连接",
            "Server restored; reconnecting",
        ),
        (
            "远端已上线，准备重新连接",
            "Remote computer is online; reconnecting",
        ),
        ("正在建立端到端会话", "Establishing end-to-end session"),
        (
            "正在重新建立端到端会话",
            "Re-establishing end-to-end session",
        ),
        (
            "已保存的恢复凭证失效，正在使用控制码重新连接",
            "Saved reconnect credential expired; retrying with the control code",
        ),
        ("端到端会话已建立", "End-to-end session established"),
        (
            "多次自动重连仍然失败，请手动重试",
            "Automatic reconnection failed; retry manually",
        ),
        ("视频解码队列繁忙", "Video decoder is busy"),
        ("软件解码", "software decoding"),
        ("正在接收远程桌面", "Receiving remote desktop"),
        (
            "端到端会话已建立，等待远程桌面",
            "End-to-end session established; waiting for the remote desktop",
        ),
        ("等待远端用户同意", "Waiting for the remote user to approve"),
        (
            "远端当前离线，将在上线后自动连接",
            "Remote computer is offline; it will reconnect automatically",
        ),
        ("远程桌面实时画面", "Live remote desktop"),
        ("本机剪贴板没有文本", "No text on the local clipboard"),
        (
            "无法读取本机剪贴板文本",
            "Can't read text from the local clipboard",
        ),
        (
            "声音设备没有开始播放",
            "The audio device did not start playback",
        ),
        ("没有默认输出设备", "No default audio output device"),
        ("没有默认输入设备", "No default microphone input device"),
        (
            "输入设备报告了零声道",
            "The microphone input device reported zero channels",
        ),
    ];
    if let Some((_, translated)) = EXACT.iter().find(|(source, _)| *source == text) {
        return Cow::Borrowed(translated);
    }
    if let Some(count) = text
        .strip_prefix("已向远端输入 ")
        .and_then(|value| value.strip_suffix(" 个字符"))
    {
        return Cow::Owned(format!("Typed {count} characters on the remote computer"));
    }
    if let Some(codec) = text
        .strip_prefix("当前构建暂不支持 ")
        .and_then(|value| value.strip_suffix(" 解码"))
    {
        return Cow::Owned(format!("This build cannot decode {codec}"));
    }
    const PREFIXES: &[(&str, &str)] = &[
        ("服务器断开：", "Server disconnected: "),
        (
            "连接中断，准备自动重连：",
            "Connection interrupted; reconnecting: ",
        ),
        ("连接已结束：", "Connection ended: "),
        ("H.264 解码失败：", "H.264 decoding failed: "),
        ("H264 解码失败：", "H.264 decoding failed: "),
        ("无法打开解码器：", "Can't open decoder: "),
        (
            "GPU 视频初始化失败，已回退软件路径：",
            "GPU video initialization failed; using software decoding: ",
        ),
        (
            "GPU 视频不可用，已回退软件解码：",
            "GPU video became unavailable; using software decoding: ",
        ),
        ("Opus 解码器不可用：", "Opus decoder unavailable: "),
        ("无法打开声音输出：", "Can't open audio output: "),
        ("声音输出中断：", "Audio output stopped: "),
        ("暂不支持输出采样格式 ", "Unsupported output sample format "),
        ("无法打开麦克风：", "Can't open microphone input: "),
        ("麦克风采集中断：", "Microphone capture stopped: "),
        (
            "暂不支持麦克风采样格式 ",
            "Unsupported microphone sample format ",
        ),
    ];
    for (source, translated) in PREFIXES {
        if let Some(detail) = text.strip_prefix(source) {
            return Cow::Owned(format!("{translated}{}", runtime_text(lang, detail)));
        }
    }
    if let Some(change) = text.strip_prefix("解码器失败，已从 ")
        && let Some((from, to)) = change.split_once(" 切换到 ")
    {
        return Cow::Owned(format!("Decoder failed; switched from {from} to {to}"));
    }
    if let Some((codec, rest)) = text.split_once(" 解码失败（")
        && let Some((attempt, detail)) = rest.split_once("）：")
    {
        return Cow::Owned(format!("{codec} decoding failed ({attempt}): {detail}"));
    }
    if let Some(decoder) = text.strip_prefix("GPU 直出实时画面 · ") {
        return Cow::Owned(format!("Live GPU video · {}", runtime_text(lang, decoder)));
    }
    Cow::Borrowed(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_messages_keep_diagnostics_but_translate_the_actionable_prefix() {
        assert_eq!(
            runtime_text(Lang::En, "H.264 解码失败：bad frame"),
            "H.264 decoding failed: bad frame"
        );
        assert_eq!(
            runtime_text(Lang::Zh, "H.264 解码失败：bad frame"),
            "H.264 解码失败：bad frame"
        );
        assert_eq!(
            runtime_text(Lang::En, "已向远端输入 27 个字符"),
            "Typed 27 characters on the remote computer"
        );
        assert_eq!(
            runtime_text(Lang::En, "当前构建暂不支持 HEVC 解码"),
            "This build cannot decode HEVC"
        );
        assert_eq!(
            runtime_text(Lang::En, "无法打开声音输出：没有默认输出设备"),
            "Can't open audio output: No default audio output device"
        );
        assert_eq!(
            runtime_text(Lang::En, "无法打开麦克风：没有默认输入设备"),
            "Can't open microphone input: No default microphone input device"
        );
        assert_eq!(
            runtime_text(Lang::En, "已保存的恢复凭证失效，正在使用控制码重新连接"),
            "Saved reconnect credential expired; retrying with the control code"
        );
        assert_eq!(
            runtime_text(Lang::En, "正在重新建立端到端会话"),
            "Re-establishing end-to-end session"
        );
        assert_eq!(
            runtime_text(Lang::En, "端到端会话已建立，等待远程桌面"),
            "End-to-end session established; waiting for the remote desktop"
        );
        assert_eq!(
            runtime_text(Lang::En, "H264 解码失败：bad frame"),
            "H.264 decoding failed: bad frame"
        );
        assert_eq!(
            runtime_text(Lang::En, "解码器失败，已从 Av1 切换到 H264"),
            "Decoder failed; switched from Av1 to H264"
        );
        assert_eq!(
            runtime_text(Lang::En, "HEVC 解码失败（2/4）：bad packet"),
            "HEVC decoding failed (2/4): bad packet"
        );
        assert_eq!(
            runtime_text(
                Lang::En,
                "GPU 视频初始化失败，已回退软件路径：driver unavailable"
            ),
            "GPU video initialization failed; using software decoding: driver unavailable"
        );
        assert_eq!(
            runtime_text(Lang::En, "无法打开解码器：missing library"),
            "Can't open decoder: missing library"
        );
        assert_eq!(
            runtime_text(Lang::En, "GPU 视频不可用，已回退软件解码：device lost"),
            "GPU video became unavailable; using software decoding: device lost"
        );
        assert_eq!(
            runtime_text(Lang::En, "GPU 直出实时画面 · 软件解码"),
            "Live GPU video · software decoding"
        );
    }
}
