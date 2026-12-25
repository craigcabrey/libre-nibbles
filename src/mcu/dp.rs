use serde::{Deserialize, Serialize};

/// Confirmed DP IDs for the Oneisall PF11 companion MCU.
pub const DP_MEAL_PLAN: u8 = 0x01; // RAW
#[allow(dead_code)] // Documented MCU DP catalog entry (reserved for future use).
pub const DP_QUICK_FEED_BOOL: u8 = 0x02; // Bool
pub const DP_MANUAL_FEED: u8 = 0x03; // Value (u32 BE)
pub const DP_FEED_STATE: u8 = 0x04; // Enum (u8)
#[allow(dead_code)] // Documented MCU DP catalog entry (reserved for future use).
pub const DP_VALUE_0A: u8 = 0x0A; // Value
#[allow(dead_code)] // Documented MCU DP catalog entry (reserved for future use).
pub const DP_BOOL_0B: u8 = 0x0B; // Bool
pub const DP_FAULT_BITMAP: u8 = 0x0D; // Bitmap (u8)
pub const DP_FEED_REPORT: u8 = 0x0E; // Value (u32 BE)
#[allow(dead_code)] // Documented MCU DP catalog entry (reserved for future use).
pub const DP_VALUE_10: u8 = 0x10; // Value
pub const DP_INDICATOR_LED: u8 = 0x11; // Bool
#[allow(dead_code)] // Documented MCU DP catalog entry (reserved for future use).
pub const DP_BOOL_17: u8 = 0x17; // Bool
#[allow(dead_code)] // Documented MCU DP catalog entry (reserved for future use).
pub const DP_BOOL_18: u8 = 0x18; // Bool
#[allow(dead_code)] // Documented MCU DP catalog entry (reserved for future use).
pub const DP_START_AUDIO_REC: u8 = 0x6F;
#[allow(dead_code)] // Documented MCU DP catalog entry (reserved for future use).
pub const DP_STOP_AUDIO_REC: u8 = 0x70;
pub const DP_PLAY_MEAL_CALL_AUDIO: u8 = 0x71; // Value (u32 BE)
#[allow(dead_code)] // Documented MCU DP catalog entry (reserved for future use).
pub const DP_BOOL_94: u8 = 0x94; // Bool

/// Fault bitmap bit flags inside `DP 0x0D`.
pub const FAULT_FOOD_JAM: u8 = 0x01;
pub const FAULT_LOW_FOOD: u8 = 0x02;
pub const FAULT_FOOD_EMPTY: u8 = 0x04;
pub const FAULT_MOTOR_OR_BATTERY: u8 = 0x08;
pub const FAULT_LID_OR_POWER: u8 = 0x10;

/// Decode a `DP 0x0D` fault bitmap into named fault strings.
/// Emits known flag names plus `"fault_bit_<n>"` for any set bits in `5..8`.
pub fn decode_faults(bitmap: u8) -> Vec<String> {
    let mut out = Vec::new();
    if (bitmap & FAULT_FOOD_JAM) != 0 {
        out.push("food_jam".to_string());
    }
    if (bitmap & FAULT_LOW_FOOD) != 0 {
        out.push("low_food".to_string());
    }
    if (bitmap & FAULT_FOOD_EMPTY) != 0 {
        out.push("food_empty".to_string());
    }
    if (bitmap & FAULT_MOTOR_OR_BATTERY) != 0 {
        out.push("motor_or_battery_fault".to_string());
    }
    if (bitmap & FAULT_LID_OR_POWER) != 0 {
        out.push("lid_or_power_fault".to_string());
    }
    for bit in 5..8u8 {
        if (bitmap & (1u8 << bit)) != 0 {
            out.push(format!("fault_bit_{bit}"));
        }
    }
    out
}

/// Confirmed Tuya MSB-first day-of-week bit flags for `DP 0x01` `days_mask`.
/// Verified live on Oneisall PF11 MCU `v2.24.24`.
#[allow(dead_code)] // Exported public protocol constants verified by unit tests.
pub const DAY_MON: u8 = 0x40; // bit 6
#[allow(dead_code)]
pub const DAY_TUE: u8 = 0x20; // bit 5
#[allow(dead_code)]
pub const DAY_WED: u8 = 0x10; // bit 4
#[allow(dead_code)]
pub const DAY_THU: u8 = 0x08; // bit 3
#[allow(dead_code)]
pub const DAY_FRI: u8 = 0x04; // bit 2
#[allow(dead_code)]
pub const DAY_SAT: u8 = 0x02; // bit 1
#[allow(dead_code)]
pub const DAY_SUN: u8 = 0x01; // bit 0
#[allow(dead_code)]
pub const DAYS_ALL: u8 = 0x7F;
#[allow(dead_code)]
pub const DAYS_WEEKDAYS: u8 = 0x7C;
#[allow(dead_code)]
pub const DAYS_WEEKENDS: u8 = 0x03;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DpWireType {
    Raw = 0,
    Bool = 1,
    Value = 2,
    String = 3,
    Enum = 4,
    Bitmap = 5,
}

impl DpWireType {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Raw),
            1 => Some(Self::Bool),
            2 => Some(Self::Value),
            3 => Some(Self::String),
            4 => Some(Self::Enum),
            5 => Some(Self::Bitmap),
            _ => None,
        }
    }

    pub fn to_byte(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpEntry {
    pub id: u8,
    pub wire_type: DpWireType,
    pub value: Vec<u8>,
}

impl DpEntry {
    pub fn raw(id: u8, bytes: Vec<u8>) -> Self {
        Self {
            id,
            wire_type: DpWireType::Raw,
            value: bytes,
        }
    }

    pub fn bool(id: u8, val: bool) -> Self {
        Self {
            id,
            wire_type: DpWireType::Bool,
            value: vec![u8::from(val)],
        }
    }

    pub fn value_u32(id: u8, val: u32) -> Self {
        Self {
            id,
            wire_type: DpWireType::Value,
            value: val.to_be_bytes().to_vec(),
        }
    }

    #[allow(dead_code)] // Full DP TLV constructor API for Phase 2 helpers.
    pub fn enum_u8(id: u8, val: u8) -> Self {
        Self {
            id,
            wire_type: DpWireType::Enum,
            value: vec![val],
        }
    }

    #[allow(dead_code)] // Full DP TLV constructor API for tests and Phase 2 helpers.
    pub fn bitmap_u8(id: u8, val: u8) -> Self {
        Self {
            id,
            wire_type: DpWireType::Bitmap,
            value: vec![val],
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        self.value.first().map(|&b| b != 0)
    }

    pub fn as_u32(&self) -> Option<u32> {
        if self.value.len() == 4 {
            Some(u32::from_be_bytes([
                self.value[0],
                self.value[1],
                self.value[2],
                self.value[3],
            ]))
        } else {
            None
        }
    }

    pub fn as_u8(&self) -> Option<u8> {
        self.value.first().copied()
    }

    pub fn encode(&self) -> Vec<u8> {
        let len = self.value.len() as u16;
        let mut out = Vec::with_capacity(4 + self.value.len());
        out.push(self.id);
        out.push(self.wire_type.to_byte());
        out.push((len >> 8) as u8);
        out.push((len & 0xFF) as u8);
        out.extend_from_slice(&self.value);
        out
    }

    pub fn describe(&self) -> String {
        match self.wire_type {
            DpWireType::Bool => format!("bool({})", self.as_bool().unwrap_or(false)),
            DpWireType::Value => match self.as_u32() {
                Some(v) => format!("u32({v})"),
                None => format!("value(0x{})", encode_hex(&self.value)),
            },
            DpWireType::Enum => match self.as_u8() {
                Some(v) if self.id == DP_FEED_STATE => format!("enum({v}:{})", feed_state_label(v)),
                Some(v) => format!("enum({v})"),
                None => "enum(?)".to_string(),
            },
            DpWireType::Bitmap => match self.as_u8() {
                Some(v) if self.id == DP_FAULT_BITMAP => {
                    let low = (v & FAULT_LOW_FOOD) != 0;
                    let names = decode_faults(v);
                    format!(
                        "bitmap(0x{v:02x}, low_food={low}, faults=[{}])",
                        names.join(",")
                    )
                }
                Some(v) => format!("bitmap(0x{v:02x})"),
                None => "bitmap(?)".to_string(),
            },
            DpWireType::String => String::from_utf8_lossy(&self.value).to_string(),
            DpWireType::Raw => format!("raw({}B: {})", self.value.len(), encode_hex(&self.value)),
        }
    }
}

pub fn feed_state_label(code: u8) -> &'static str {
    match code {
        0 => "idle",
        1 => "feeding",
        2 => "done",
        3 => "fault",
        _ => "unknown",
    }
}

pub fn parse_dps(payload: &[u8]) -> Result<Vec<DpEntry>, String> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < payload.len() {
        if idx + 4 > payload.len() {
            return Err(format!("truncated DP TLV header at offset {idx}"));
        }
        let id = payload[idx];
        let wt_byte = payload[idx + 1];
        let len = u16::from_be_bytes([payload[idx + 2], payload[idx + 3]]) as usize;
        idx += 4;
        if idx + len > payload.len() {
            return Err(format!(
                "truncated DP 0x{id:02x} value: expected {len} bytes, {} remaining",
                payload.len() - idx
            ));
        }
        let wire_type = DpWireType::from_byte(wt_byte)
            .ok_or_else(|| format!("unknown DP wire type {wt_byte} for DP 0x{id:02x}"))?;
        let value = payload[idx..idx + len].to_vec();
        idx += len;
        out.push(DpEntry {
            id,
            wire_type,
            value,
        });
    }
    Ok(out)
}

#[allow(dead_code)] // Multi-DP batch encoder reserved for Phase 2 protocol helpers.
pub fn encode_dps(entries: &[DpEntry]) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in entries {
        out.extend_from_slice(&entry.encode());
    }
    out
}

/// Verified 5-byte `DP 0x01` meal plan slot `[days_mask, hour, minute, portions, enabled]`.
/// Empirically verified live on Oneisall PF11 MCU `v2.24.24` (empty clear payload is `len=0`;
/// MCU echoes `0x00`). `days_mask` uses Tuya MSB-first bits (`DAY_MON = 0x40` .. `DAY_SUN = 0x01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MealSlot {
    pub days_mask: u8,
    pub hour: u8,
    pub minute: u8,
    pub portions: u8,
    pub enabled: bool,
}

impl MealSlot {
    pub fn validate(&self, max_portions: u8) -> Result<(), String> {
        if self.hour > 23 {
            return Err(format!("invalid hour {}", self.hour));
        }
        if self.minute > 59 {
            return Err(format!("invalid minute {}", self.minute));
        }
        if self.portions == 0 || self.portions > max_portions {
            return Err(format!(
                "portions {} out of range 1..={max_portions}",
                self.portions
            ));
        }
        Ok(())
    }

    pub fn to_bytes(self) -> [u8; 5] {
        [
            self.days_mask,
            self.hour,
            self.minute,
            self.portions,
            u8::from(self.enabled),
        ]
    }
}

pub fn decode_meal_plan(raw: &[u8]) -> Option<Vec<MealSlot>> {
    if !raw.len().is_multiple_of(5) {
        return None;
    }
    let mut slots = Vec::with_capacity(raw.len() / 5);
    for chunk in raw.as_chunks::<5>().0 {
        if chunk[1] > 23 || chunk[2] > 59 || chunk[4] > 1 {
            return None;
        }
        slots.push(MealSlot {
            days_mask: chunk[0],
            hour: chunk[1],
            minute: chunk[2],
            portions: chunk[3],
            enabled: chunk[4] != 0,
        });
    }
    Some(slots)
}

pub fn encode_meal_plan(slots: &[MealSlot]) -> Vec<u8> {
    let mut out = Vec::with_capacity(slots.len() * 5);
    for slot in slots {
        out.extend_from_slice(&slot.to_bytes());
    }
    out
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

pub fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let cleaned: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .collect();
    if !cleaned.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(cleaned.len() / 2);
    let bytes = cleaned.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = from_hex_digit(bytes[i])?;
        let lo = from_hex_digit(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dp_tlv_roundtrip_and_golden_feed() {
        let feed_dp = DpEntry::value_u32(DP_MANUAL_FEED, 1);
        let encoded = feed_dp.encode();
        assert_eq!(
            encoded,
            vec![0x03, 0x02, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01]
        );

        let parsed = parse_dps(&encoded).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, DP_MANUAL_FEED);
        assert_eq!(parsed[0].as_u32(), Some(1));
    }

    #[test]
    fn fault_bitmap_detects_low_food() {
        let entry = DpEntry::bitmap_u8(DP_FAULT_BITMAP, 0x02);
        assert_eq!(entry.as_u8(), Some(0x02));
        assert!(entry.describe().contains("low_food=true"));

        let clear = DpEntry::bitmap_u8(DP_FAULT_BITMAP, 0x00);
        assert!(clear.describe().contains("low_food=false"));
    }

    #[test]
    fn decode_faults_names_all_bits() {
        assert!(decode_faults(0x00).is_empty());
        assert_eq!(decode_faults(FAULT_FOOD_JAM), vec!["food_jam"]);
        assert_eq!(decode_faults(FAULT_LOW_FOOD), vec!["low_food"]);
        assert_eq!(decode_faults(FAULT_FOOD_EMPTY), vec!["food_empty"]);
        assert_eq!(
            decode_faults(FAULT_MOTOR_OR_BATTERY),
            vec!["motor_or_battery_fault"]
        );
        assert_eq!(
            decode_faults(FAULT_LID_OR_POWER),
            vec!["lid_or_power_fault"]
        );
        assert_eq!(
            decode_faults(0xFF),
            vec![
                "food_jam",
                "low_food",
                "food_empty",
                "motor_or_battery_fault",
                "lid_or_power_fault",
                "fault_bit_5",
                "fault_bit_6",
                "fault_bit_7",
            ]
        );
    }

    #[test]
    fn meal_plan_5byte_and_opaque_fallback() {
        let slots = vec![
            MealSlot {
                days_mask: 0x7F,
                hour: 7,
                minute: 30,
                portions: 2,
                enabled: true,
            },
            MealSlot {
                days_mask: 0x7F,
                hour: 18,
                minute: 0,
                portions: 3,
                enabled: false,
            },
        ];
        let raw = encode_meal_plan(&slots);
        assert_eq!(raw.len(), 10);
        assert_eq!(decode_meal_plan(&raw), Some(slots));

        // Non-5-byte raw payload returns None so UI falls back to hex.
        assert_eq!(decode_meal_plan(&[0x01, 0x02, 0x03]), None);
        assert_eq!(
            decode_hex(&encode_hex(&[0xde, 0xad, 0xbe, 0xef])),
            Some(vec![0xde, 0xad, 0xbe, 0xef])
        );
    }

    #[test]
    fn day_mask_constants_match_live_tuya_msb_first() {
        assert_eq!(DAY_MON, 0x40);
        assert_eq!(DAY_TUE, 0x20);
        assert_eq!(DAY_WED, 0x10);
        assert_eq!(DAY_THU, 0x08);
        assert_eq!(DAY_FRI, 0x04);
        assert_eq!(DAY_SAT, 0x02);
        assert_eq!(DAY_SUN, 0x01);
        assert_eq!(DAYS_WEEKDAYS, 0x7C);
        assert_eq!(
            DAYS_WEEKDAYS,
            DAY_MON | DAY_TUE | DAY_WED | DAY_THU | DAY_FRI
        );
        assert_eq!(DAYS_WEEKENDS, 0x03);
        assert_eq!(DAYS_WEEKENDS, DAY_SAT | DAY_SUN);
        assert_eq!(DAYS_ALL, 0x7F);
        assert_eq!(DAYS_ALL, DAYS_WEEKDAYS | DAYS_WEEKENDS);
    }

    #[test]
    fn meal_plan_matches_live_captured_frame() {
        // Live captured frame from PF11 MCU v2.24.24: Mon 10:01, 1 portion, enabled.
        let captured = decode_hex("40 0a 01 01 01").unwrap();
        let expected = vec![MealSlot {
            days_mask: DAY_MON,
            hour: 10,
            minute: 1,
            portions: 1,
            enabled: true,
        }];
        assert_eq!(decode_meal_plan(&captured), Some(expected.clone()));
        assert_eq!(encode_meal_plan(&expected), captured);
        assert_eq!(encode_hex(&encode_meal_plan(&expected)), "400a010101");
    }
}
