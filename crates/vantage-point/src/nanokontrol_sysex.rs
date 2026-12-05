//! KORG nanoKONTROL2 SysEx プロトコル実装（KORG MIDI Implementation Rev 1.00 準拠）。
//!
//! ## 責務分離
//! - data / calculations:
//!   - 7-bit ⇄ 8-bit 変換（NOTE 1 & 2: 339 bytes = `7*48+3` ⇄ 388 MIDI bytes = `8*48+4`）
//!   - Universal Device Inquiry / Current Scene Data Dump / Scene Write Request / ACK・NAK の生成と解析
//!   - Current Scene Data Dump の総バイト長は 402 bytes（7 byte ヘッダ + 6 byte `[7F, 7F, 02, 03, 05, 40]`
//!     + 388 byte packed data + 1 byte EOX `F7`、`0x03<<7 | 0x05 = 389 = 1(Func=40) + 388(data)`）
//! - actions:
//!   - [`SysexTransport`] 経由の送受信（本番は `vp-daemon` の LNX lease 仮想ポートのみ。物理ポートは一切開かない）
//!   - 書き換え前の生 SysEx バックアップ保存（`vp_state_dir()/backup/nanokontrol2-scene-<stamp>.syx`）

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Unpacked Scene Parameter 総バイト数（TABLE 1: 0..=338）。
pub const SCENE_UNPACKED_LEN: usize = 339;

/// Packed 7-bit MIDI データ長（NOTE 1: `8 * 48 + (3 + 1) = 388`）。
pub const SCENE_PACKED_LEN: usize = 388;

/// Current Scene Data Dump SysEx フレーム長（13 prefix + 388 packed + 1 EOX = 402 bytes）。
pub const SCENE_DUMP_SYSEX_LEN: usize = 402;

/// Universal Device Inquiry Request（任意チャンネル `0x7F`）。
pub const UNIVERSAL_DEVICE_INQUIRY: [u8; 6] = [0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7];

const KORG_ID: u8 = 0x42;
const NANOKONTROL2_PROJECT: [u8; 4] = [0x00, 0x01, 0x13, 0x00];
const INQUIRY_TIMEOUT: Duration = Duration::from_millis(500);
const SYSEX_REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// nanoKONTROL2 の LED Mode（TABLE 1 offset 2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedMode {
    Internal,
    External,
}

impl LedMode {
    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Internal => 0,
            Self::External => 1,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::External => "external",
        }
    }

    pub const fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Internal),
            1 => Some(Self::External),
            _ => None,
        }
    }

    pub fn parse_str(s: &str) -> Result<Self> {
        match s {
            "internal" => Ok(Self::Internal),
            "external" => Ok(Self::External),
            other => bail!(
                "不正な LED Mode です: '{other}'（external または internal を指定してください）"
            ),
        }
    }
}

/// nanoKONTROL2 の Common Parameters（TABLE 1 offset 0..=2）要約。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneStatus {
    /// Global MIDI Channel（0-based `0..=15`、機材表記は +1 の 1..=16）。
    pub global_channel: u8,
    /// Control Mode（0 = CC Mode）。
    pub control_mode: u8,
    /// LED Mode（`internal` / `external` / 未知値なら生数値）。
    pub led_mode: String,
    pub led_mode_raw: u8,
    pub raw_sysex_len: usize,
}

/// `led-mode` 書き換え結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedModeResult {
    pub changed: bool,
    pub global_channel: u8,
    pub previous: String,
    pub current: String,
    pub backup_path: String,
    pub message: String,
}

/// KORG Packet Communication（Command `0x5F`）の応答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketReply {
    DataLoadCompleted,
    DataLoadError,
    WriteCompleted,
    WriteError,
}

// ─── calculations（純粋）──────────────────────────────────

/// KORG NOTE 2 の 8-bit → 7-bit パック変換。
///
/// 7 バイトごとに先頭 MSB バイト（bit 0 = `7n+0` の b7 〜 bit 6 = `7n+6` の b7、bit 7 = 0）を置き、
/// 後続に各バイトの下位 7 bit を並べる。端数 `r` バイト（339 バイトなら `r = 3`）は
/// 先頭 MSB バイト（bit `0..r` に各 b7）+ `r` バイト = `r + 1` バイトになる。
pub fn pack_korg_7bit(unpacked: &[u8]) -> Vec<u8> {
    let full_sets = unpacked.len() / 7;
    let rem = unpacked.len() % 7;
    let packed_len = full_sets * 8 + if rem == 0 { 0 } else { rem + 1 };
    let mut out = Vec::with_capacity(packed_len);
    for chunk in unpacked.chunks(7) {
        let mut msb = 0u8;
        for (j, &b) in chunk.iter().enumerate() {
            if (b & 0x80) != 0 {
                msb |= 1 << j;
            }
        }
        out.push(msb);
        for &b in chunk {
            out.push(b & 0x7F);
        }
    }
    out
}

/// KORG NOTE 2 の 7-bit → 8-bit アンパック変換。
pub fn unpack_korg_7bit(packed: &[u8], expected_unpacked_len: usize) -> Result<Vec<u8>> {
    let full_sets = expected_unpacked_len / 7;
    let rem = expected_unpacked_len % 7;
    let expected_packed_len = full_sets * 8 + if rem == 0 { 0 } else { rem + 1 };
    if packed.len() != expected_packed_len {
        bail!(
            "packed 長が不正です: expected {} bytes for {} unpacked bytes, got {}",
            expected_packed_len,
            expected_unpacked_len,
            packed.len()
        );
    }
    if let Some((idx, &b)) = packed.iter().enumerate().find(|&(_, &b)| b >= 0x80) {
        bail!("packed MIDI byte[{idx}] が 7-bit 範囲外です: 0x{b:02X}");
    }

    let mut out = Vec::with_capacity(expected_unpacked_len);
    for chunk in packed.chunks(8) {
        let msb = chunk[0];
        let data = &chunk[1..];
        for (j, &low7) in data.iter().enumerate() {
            let bit7 = ((msb >> j) & 1) << 7;
            out.push(low7 | bit7);
        }
    }
    debug_assert_eq!(out.len(), expected_unpacked_len);
    Ok(out)
}

/// Device Inquiry Reply（1-2）または Search Device Reply（1-4）から nanoKONTROL2 の Global MIDI Channel (`0..=15`) を抽出する。
pub fn parse_device_inquiry_reply(bytes: &[u8]) -> Option<u8> {
    // 1-2 Universal Device Inquiry Reply (15 bytes):
    // F0 7E 0g 06 02 42 13 01 00 00 xx xx xx xx F7
    if bytes.len() == 15
        && bytes[0] == 0xF0
        && bytes[1] == 0x7E
        && bytes[2] < 0x10
        && bytes[3] == 0x06
        && bytes[4] == 0x02
        && bytes[5..10] == [0x42, 0x13, 0x01, 0x00, 0x00]
        && bytes[14] == 0xF7
    {
        return Some(bytes[2]);
    }
    // 1-4 Search Device Reply (15 bytes):
    // F0 42 50 01 0g dd 13 01 00 00 xx xx xx xx F7
    if bytes.len() == 15
        && bytes[0..4] == [0xF0, 0x42, 0x50, 0x01]
        && bytes[4] < 0x10
        && bytes[6..10] == [0x13, 0x01, 0x00, 0x00]
        && bytes[14] == 0xF7
    {
        return Some(bytes[4]);
    }
    None
}

fn header(global_ch: u8) -> [u8; 7] {
    [
        0xF0,
        KORG_ID,
        0x40 | (global_ch & 0x0F),
        NANOKONTROL2_PROJECT[0],
        NANOKONTROL2_PROJECT[1],
        NANOKONTROL2_PROJECT[2],
        NANOKONTROL2_PROJECT[3],
    ]
}

/// (1) Current Scene Data Dump Request: `F0 42 4g 00 01 13 00 1F 10 00 F7`
pub fn scene_dump_request(global_ch: u8) -> Vec<u8> {
    let mut msg = Vec::with_capacity(11);
    msg.extend_from_slice(&header(global_ch));
    msg.extend_from_slice(&[0x1F, 0x10, 0x00, 0xF7]);
    msg
}

/// (2) Scene Write Request: `F0 42 4g 00 01 13 00 1F 11 00 F7`
pub fn scene_write_request(global_ch: u8) -> Vec<u8> {
    let mut msg = Vec::with_capacity(11);
    msg.extend_from_slice(&header(global_ch));
    msg.extend_from_slice(&[0x1F, 0x11, 0x00, 0xF7]);
    msg
}

/// (5) Current Scene Data Dump（402 bytes）を生成する。
pub fn build_scene_dump(global_ch: u8, unpacked: &[u8; SCENE_UNPACKED_LEN]) -> Vec<u8> {
    let packed = pack_korg_7bit(unpacked);
    debug_assert_eq!(packed.len(), SCENE_PACKED_LEN);
    let mut msg = Vec::with_capacity(SCENE_DUMP_SYSEX_LEN);
    msg.extend_from_slice(&header(global_ch));
    // 7F (Variable Data Dump), 7F (Over 0x7F Data), 02 (2Bytes structure),
    // 03 05 (Num of Data = 1 + 388 = 389 = 0b11_0000101), 40 (Current Scene Data Dump)
    msg.extend_from_slice(&[0x7F, 0x7F, 0x02, 0x03, 0x05, 0x40]);
    msg.extend_from_slice(&packed);
    msg.push(0xF7);
    debug_assert_eq!(msg.len(), SCENE_DUMP_SYSEX_LEN);
    msg
}

/// (5) Current Scene Data Dump（402 bytes）を検証し 339 バイトへアンパックする。
pub fn parse_scene_dump(global_ch: u8, bytes: &[u8]) -> Result<[u8; SCENE_UNPACKED_LEN]> {
    if bytes.len() != SCENE_DUMP_SYSEX_LEN {
        bail!(
            "Current Scene Data Dump の長さが不正です: expected {SCENE_DUMP_SYSEX_LEN}, got {}",
            bytes.len()
        );
    }
    let expected_hdr = header(global_ch);
    if bytes[0..7] != expected_hdr {
        bail!("Current Scene Data Dump のヘッダが一致しません");
    }
    if bytes[7..13] != [0x7F, 0x7F, 0x02, 0x03, 0x05, 0x40]
        || bytes[SCENE_DUMP_SYSEX_LEN - 1] != 0xF7
    {
        bail!("Current Scene Data Dump のフォーマット識別子が一致しません");
    }
    let unpacked = unpack_korg_7bit(&bytes[13..13 + SCENE_PACKED_LEN], SCENE_UNPACKED_LEN)?;
    let mut arr = [0u8; SCENE_UNPACKED_LEN];
    arr.copy_from_slice(&unpacked);
    Ok(arr)
}

/// (6)〜(9) Packet Communication ACK / NAK（11 bytes）を解析する。
pub fn parse_packet_reply(global_ch: u8, bytes: &[u8]) -> Option<PacketReply> {
    if bytes.len() != 11 {
        return None;
    }
    if bytes[0..7] != header(global_ch) || bytes[7] != 0x5F || bytes[9] != 0x00 || bytes[10] != 0xF7
    {
        return None;
    }
    match bytes[8] {
        0x23 => Some(PacketReply::DataLoadCompleted),
        0x24 => Some(PacketReply::DataLoadError),
        0x21 => Some(PacketReply::WriteCompleted),
        0x22 => Some(PacketReply::WriteError),
        _ => None,
    }
}

/// 339 バイトの scene から LED Mode の 1 バイトだけ差し替える（他の 338 バイトは完全保持）。
pub fn patch_led_mode(
    scene: &[u8; SCENE_UNPACKED_LEN],
    target: LedMode,
) -> [u8; SCENE_UNPACKED_LEN] {
    let mut next = *scene;
    next[2] = target.as_byte();
    next
}

fn led_mode_label(raw: u8) -> String {
    LedMode::from_byte(raw)
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| format!("unknown({raw})"))
}

// ─── actions（抽象トランスポート経由の SysEx 対話）──────────

/// nanoKONTROL2 との SysEx 送受信トランスポート（本番 = LNX lease 仮想ポート、テスト = モック）。
#[async_trait::async_trait]
pub trait SysexTransport: Send + Sync {
    async fn send(&self, bytes: &[u8]) -> Result<()>;
    async fn recv(&mut self, timeout: Duration) -> Option<Vec<u8>>;
}

/// Universal Device Inquiry で Global MIDI Channel (`0..=15`) を自動検出する。応答が無ければ `0` (Ch1)。
pub async fn detect_global_channel(transport: &mut dyn SysexTransport) -> Result<u8> {
    transport
        .send(&UNIVERSAL_DEVICE_INQUIRY)
        .await
        .context("Universal Device Inquiry の送信に失敗しました")?;
    let deadline = Instant::now() + INQUIRY_TIMEOUT;
    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        if rem.is_zero() {
            break;
        }
        let Some(msg) = transport.recv(rem).await else {
            break;
        };
        if let Some(ch) = parse_device_inquiry_reply(&msg) {
            return Ok(ch);
        }
    }
    tracing::debug!(
        "nanoKONTROL2 Device Inquiry 応答なし — Global Channel 0 (Ch1) にフォールバック"
    );
    Ok(0)
}

/// Current Scene Data Dump Request を送り、応答の生 SysEx とアンパック済み 339 バイトを返す。
pub async fn read_current_scene(
    transport: &mut dyn SysexTransport,
    global_ch: u8,
) -> Result<(Vec<u8>, [u8; SCENE_UNPACKED_LEN])> {
    let req = scene_dump_request(global_ch);
    transport
        .send(&req)
        .await
        .context("Current Scene Data Dump Request の送信に失敗しました")?;
    let deadline = Instant::now() + SYSEX_REPLY_TIMEOUT;
    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        if rem.is_zero() {
            break;
        }
        let Some(msg) = transport.recv(rem).await else {
            break;
        };
        if msg.len() == SCENE_DUMP_SYSEX_LEN
            && let Ok(unpacked) = parse_scene_dump(global_ch, &msg)
        {
            return Ok((msg, unpacked));
        }
        if parse_packet_reply(global_ch, &msg) == Some(PacketReply::DataLoadError) {
            bail!("nanoKONTROL2 が Current Scene Data Dump Request を拒否しました (NAK 0x24)");
        }
    }
    bail!(
        "nanoKONTROL2 から Current Scene Data Dump 応答がタイムアウトしました（{}秒）",
        SYSEX_REPLY_TIMEOUT.as_secs()
    )
}

async fn wait_for_packet_reply(
    transport: &mut dyn SysexTransport,
    global_ch: u8,
    expected_ok: PacketReply,
    expected_err: PacketReply,
    op_label: &str,
) -> Result<()> {
    let deadline = Instant::now() + SYSEX_REPLY_TIMEOUT;
    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        if rem.is_zero() {
            break;
        }
        let Some(msg) = transport.recv(rem).await else {
            break;
        };
        if let Some(reply) = parse_packet_reply(global_ch, &msg) {
            if reply == expected_ok {
                return Ok(());
            }
            if reply == expected_err {
                bail!("nanoKONTROL2 が {op_label} でエラー応答を返しました ({reply:?})");
            }
        }
    }
    bail!(
        "nanoKONTROL2 から {op_label} の応答がタイムアウトしました（{}秒）",
        SYSEX_REPLY_TIMEOUT.as_secs()
    )
}

fn save_scene_backup(backup_dir: &Path, raw_sysex: &[u8]) -> Result<PathBuf> {
    std::fs::create_dir_all(backup_dir).with_context(|| {
        format!(
            "バックアップディレクトリを作成できません: {}",
            backup_dir.display()
        )
    })?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
    let path = backup_dir.join(format!("nanokontrol2-scene-{stamp}.syx"));
    std::fs::write(&path, raw_sysex)
        .with_context(|| format!("シーンバックアップの保存に失敗しました: {}", path.display()))?;
    Ok(path)
}

/// nanoKONTROL2 の現在の Scene 状態（Global Ch / Control Mode / LED Mode）を読み出す。
pub async fn read_scene_status(transport: &mut dyn SysexTransport) -> Result<SceneStatus> {
    let global_ch = detect_global_channel(transport).await?;
    let (raw, unpacked) = read_current_scene(transport, global_ch).await?;
    Ok(SceneStatus {
        global_channel: unpacked[0],
        control_mode: unpacked[1],
        led_mode: led_mode_label(unpacked[2]),
        led_mode_raw: unpacked[2],
        raw_sysex_len: raw.len(),
    })
}

/// nanoKONTROL2 の LED Mode を安全に書き換える（バックアップ → 同値スキップ → 1 バイト改変 → Dump + ACK → Write + ACK → Readback 検証）。
pub async fn set_led_mode(
    transport: &mut dyn SysexTransport,
    target: LedMode,
    backup_dir: &Path,
) -> Result<LedModeResult> {
    let global_ch = detect_global_channel(transport).await?;
    let (raw_before, before) = read_current_scene(transport, global_ch).await?;
    let backup_path = save_scene_backup(backup_dir, &raw_before)?;
    let previous = led_mode_label(before[2]);

    if LedMode::from_byte(before[2]) == Some(target) {
        return Ok(LedModeResult {
            changed: false,
            global_channel: global_ch,
            previous,
            current: target.as_str().to_string(),
            backup_path: backup_path.display().to_string(),
            message: format!(
                "既に {} です（書き込みをスキップしました）",
                target.as_str()
            ),
        });
    }

    let patched = patch_led_mode(&before, target);
    let dump = build_scene_dump(global_ch, &patched);

    transport
        .send(&dump)
        .await
        .context("Current Scene Data Dump の送信に失敗しました")?;
    wait_for_packet_reply(
        transport,
        global_ch,
        PacketReply::DataLoadCompleted,
        PacketReply::DataLoadError,
        "Current Scene Data Dump (Func=40)",
    )
    .await?;

    let write_req = scene_write_request(global_ch);
    transport
        .send(&write_req)
        .await
        .context("Scene Write Request の送信に失敗しました")?;
    wait_for_packet_reply(
        transport,
        global_ch,
        PacketReply::WriteCompleted,
        PacketReply::WriteError,
        "Scene Write Request (Func=11)",
    )
    .await?;

    let (_, after) = read_current_scene(transport, global_ch).await?;
    if after[2] != target.as_byte() {
        bail!(
            "readback 検証に失敗しました: expected LED Mode={} ({}), got {}",
            target.as_str(),
            target.as_byte(),
            after[2]
        );
    }

    Ok(LedModeResult {
        changed: true,
        global_channel: global_ch,
        previous,
        current: target.as_str().to_string(),
        backup_path: backup_path.display().to_string(),
        message: format!(
            "LED Mode を {} へ変更し、readback 検証を完了しました",
            target.as_str()
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    #[test]
    fn korg_7bit_pack_unpack_matches_note2_bit_layout_and_roundtrips_339_bytes() {
        // NOTE 2 の 1 セット（7 bytes → 8 MIDI bytes）のビット位置を直接検証
        let one_set = [0x80u8, 0x01, 0xFF, 0x7F, 0x81, 0x00, 0xFE];
        let packed = pack_korg_7bit(&one_set);
        assert_eq!(packed.len(), 8);
        // bit 0 = b7(0)=1, bit 1 = b7(1)=0, bit 2 = b7(2)=1, bit 3 = b7(3)=0,
        // bit 4 = b7(4)=1, bit 5 = b7(5)=0, bit 6 = b7(6)=1 → 0b0101_0101 = 0x55
        assert_eq!(packed[0], 0b0101_0101);
        assert_eq!(&packed[1..], &[0x00, 0x01, 0x7F, 0x7F, 0x01, 0x00, 0x7E]);
        assert_eq!(unpack_korg_7bit(&packed, 7).unwrap(), one_set);

        // 端数 3 バイト（indices 336, 337, 338）のビット位置検証
        let trailing = [0x80u8, 0x02, 0xC3];
        let packed_rem = pack_korg_7bit(&trailing);
        assert_eq!(packed_rem.len(), 4);
        // bit 0 = 1 (0x80), bit 1 = 0 (0x02), bit 2 = 1 (0xC3) → 0b0000_0101 = 0x05
        assert_eq!(packed_rem[0], 0b0000_0101);
        assert_eq!(&packed_rem[1..], &[0x00, 0x02, 0x43]);
        assert_eq!(unpack_korg_7bit(&packed_rem, 3).unwrap(), trailing);

        // 339 bytes ⇄ 388 bytes の複数パターン roundtrip property テスト
        for seed in 0u8..=32 {
            let mut scene = [0u8; SCENE_UNPACKED_LEN];
            for (i, slot) in scene.iter_mut().enumerate() {
                *slot = ((i as u16 * 37 + seed as u16 * 13) & 0xFF) as u8;
            }
            // Custom DAW Assign (318..=322) の 255 や末尾バイトの MSB=1 も確実に通る
            scene[318] = 255;
            scene[336] = 0x80 | seed;
            scene[337] = 0x7F;
            scene[338] = 0xFF;

            let packed = pack_korg_7bit(&scene);
            assert_eq!(packed.len(), SCENE_PACKED_LEN);
            assert!(packed.iter().all(|&b| b < 0x80), "全 packed byte は 7-bit");
            let unpacked = unpack_korg_7bit(&packed, SCENE_UNPACKED_LEN).unwrap();
            assert_eq!(unpacked.as_slice(), scene.as_slice());
        }
    }

    #[test]
    fn scene_dump_frame_layout_and_single_byte_led_mode_patch() {
        let mut scene = [0u8; SCENE_UNPACKED_LEN];
        for (i, b) in scene.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        scene[0] = 3; // Global Ch 4
        scene[1] = 0; // CC Mode
        scene[2] = 0; // Internal

        let dump = build_scene_dump(3, &scene);
        assert_eq!(dump.len(), SCENE_DUMP_SYSEX_LEN);
        assert_eq!(
            &dump[0..13],
            &[
                0xF0, 0x42, 0x43, 0x00, 0x01, 0x13, 0x00, 0x7F, 0x7F, 0x02, 0x03, 0x05, 0x40
            ]
        );
        assert_eq!(dump[SCENE_DUMP_SYSEX_LEN - 1], 0xF7);

        let parsed = parse_scene_dump(3, &dump).unwrap();
        assert_eq!(parsed, scene);

        // LED Mode の 1 バイトだけ差し替え、他の 338 バイトは 1 ビットも変わらない
        let patched = patch_led_mode(&parsed, LedMode::External);
        assert_eq!(patched[2], 1);
        for i in 0..SCENE_UNPACKED_LEN {
            if i != 2 {
                assert_eq!(patched[i], scene[i], "byte {i} must remain identical");
            }
        }
    }

    #[test]
    fn parses_inquiry_and_packet_ack_nak_messages() {
        let inquiry_reply = [
            0xF0, 0x7E, 0x05, 0x06, 0x02, 0x42, 0x13, 0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00,
            0xF7,
        ];
        assert_eq!(parse_device_inquiry_reply(&inquiry_reply), Some(5));

        let ack_load = [
            0xF0, 0x42, 0x45, 0x00, 0x01, 0x13, 0x00, 0x5F, 0x23, 0x00, 0xF7,
        ];
        let nak_load = [
            0xF0, 0x42, 0x45, 0x00, 0x01, 0x13, 0x00, 0x5F, 0x24, 0x00, 0xF7,
        ];
        let ack_write = [
            0xF0, 0x42, 0x45, 0x00, 0x01, 0x13, 0x00, 0x5F, 0x21, 0x00, 0xF7,
        ];
        let nak_write = [
            0xF0, 0x42, 0x45, 0x00, 0x01, 0x13, 0x00, 0x5F, 0x22, 0x00, 0xF7,
        ];
        assert_eq!(
            parse_packet_reply(5, &ack_load),
            Some(PacketReply::DataLoadCompleted)
        );
        assert_eq!(
            parse_packet_reply(5, &nak_load),
            Some(PacketReply::DataLoadError)
        );
        assert_eq!(
            parse_packet_reply(5, &ack_write),
            Some(PacketReply::WriteCompleted)
        );
        assert_eq!(
            parse_packet_reply(5, &nak_write),
            Some(PacketReply::WriteError)
        );
    }

    struct MockNanoKontrol {
        global_ch: u8,
        scene: Arc<Mutex<[u8; SCENE_UNPACKED_LEN]>>,
        writes: Arc<Mutex<usize>>,
        nak_on_load: bool,
        nak_on_write: bool,
        corrupt_readback: bool,
        tx_to_host: mpsc::UnboundedSender<Vec<u8>>,
        rx_from_device: mpsc::UnboundedReceiver<Vec<u8>>,
    }

    impl MockNanoKontrol {
        fn new(global_ch: u8, initial_led_mode: u8) -> Self {
            let mut scene = [0u8; SCENE_UNPACKED_LEN];
            for (i, b) in scene.iter_mut().enumerate() {
                *b = (i % 120) as u8;
            }
            scene[0] = global_ch;
            scene[1] = 0; // CC Mode
            scene[2] = initial_led_mode;
            let (tx_to_host, rx_from_device) = mpsc::unbounded_channel();
            Self {
                global_ch,
                scene: Arc::new(Mutex::new(scene)),
                writes: Arc::new(Mutex::new(0)),
                nak_on_load: false,
                nak_on_write: false,
                corrupt_readback: false,
                tx_to_host,
                rx_from_device,
            }
        }
    }

    #[async_trait::async_trait]
    impl SysexTransport for MockNanoKontrol {
        async fn send(&self, bytes: &[u8]) -> Result<()> {
            if bytes == UNIVERSAL_DEVICE_INQUIRY {
                let _ = self.tx_to_host.send(vec![
                    0xF0,
                    0x7E,
                    self.global_ch,
                    0x06,
                    0x02,
                    0x42,
                    0x13,
                    0x01,
                    0x00,
                    0x00,
                    0x01,
                    0x00,
                    0x01,
                    0x00,
                    0xF7,
                ]);
                return Ok(());
            }
            if bytes == scene_dump_request(self.global_ch) {
                let scene = *self.scene.lock().unwrap();
                let _ = self
                    .tx_to_host
                    .send(build_scene_dump(self.global_ch, &scene));
                return Ok(());
            }
            if bytes.len() == SCENE_DUMP_SYSEX_LEN {
                let incoming = parse_scene_dump(self.global_ch, bytes)?;
                let mut reply = Vec::with_capacity(11);
                reply.extend_from_slice(&header(self.global_ch));
                if self.nak_on_load {
                    reply.extend_from_slice(&[0x5F, 0x24, 0x00, 0xF7]);
                } else {
                    if !self.corrupt_readback {
                        *self.scene.lock().unwrap() = incoming;
                    }
                    reply.extend_from_slice(&[0x5F, 0x23, 0x00, 0xF7]);
                }
                let _ = self.tx_to_host.send(reply);
                return Ok(());
            }
            if bytes == scene_write_request(self.global_ch) {
                *self.writes.lock().unwrap() += 1;
                let mut reply = Vec::with_capacity(11);
                reply.extend_from_slice(&header(self.global_ch));
                if self.nak_on_write {
                    reply.extend_from_slice(&[0x5F, 0x22, 0x00, 0xF7]);
                } else {
                    reply.extend_from_slice(&[0x5F, 0x21, 0x00, 0xF7]);
                }
                let _ = self.tx_to_host.send(reply);
                return Ok(());
            }
            bail!("unexpected SysEx sent to mock nanoKONTROL2: {:02X?}", bytes);
        }

        async fn recv(&mut self, timeout: Duration) -> Option<Vec<u8>> {
            tokio::time::timeout(timeout, self.rx_from_device.recv())
                .await
                .ok()
                .flatten()
        }
    }

    #[tokio::test]
    async fn set_led_mode_backs_up_patches_writes_and_verifies_readback() {
        let dir = tempfile::tempdir().unwrap();
        let mut mock = MockNanoKontrol::new(2, 0);
        let original = *mock.scene.lock().unwrap();

        let res = set_led_mode(&mut mock, LedMode::External, dir.path())
            .await
            .expect("external write succeeds");
        assert!(res.changed);
        assert_eq!(res.global_channel, 2);
        assert_eq!(res.previous, "internal");
        assert_eq!(res.current, "external");
        assert_eq!(*mock.writes.lock().unwrap(), 1);

        // バックアップファイルが元の生 SysEx (402 bytes) と完全一致する
        let backup_bytes = std::fs::read(&res.backup_path).unwrap();
        assert_eq!(backup_bytes, build_scene_dump(2, &original));

        // 変更後のシーンは data[2] だけ 1 に変わり、他 338 バイトは不変
        let updated = *mock.scene.lock().unwrap();
        assert_eq!(updated[2], 1);
        for i in 0..SCENE_UNPACKED_LEN {
            if i != 2 {
                assert_eq!(updated[i], original[i]);
            }
        }

        // 既に external なら Flash 書き込みをスキップする（writes は増えない）
        let skipped = set_led_mode(&mut mock, LedMode::External, dir.path())
            .await
            .expect("idempotent skip");
        assert!(!skipped.changed);
        assert!(skipped.message.contains("既に external です"));
        assert_eq!(*mock.writes.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn set_led_mode_reports_nak_and_readback_mismatch() {
        let dir = tempfile::tempdir().unwrap();

        let mut nak_load = MockNanoKontrol::new(0, 0);
        nak_load.nak_on_load = true;
        let err = set_led_mode(&mut nak_load, LedMode::External, dir.path())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("DataLoadError"), "{err}");

        let mut nak_write = MockNanoKontrol::new(0, 0);
        nak_write.nak_on_write = true;
        let err = set_led_mode(&mut nak_write, LedMode::External, dir.path())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("WriteError"), "{err}");

        let mut bad_readback = MockNanoKontrol::new(0, 0);
        bad_readback.corrupt_readback = true;
        let err = set_led_mode(&mut bad_readback, LedMode::External, dir.path())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("readback"), "{err}");
    }
}
