use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct DiscoveryMessage {
    pub topic: String,
    pub payload: String,
}

#[derive(Debug, Clone)]
pub struct DeviceTopics {
    #[allow(dead_code)] // Exposed for diagnostics and topic inspection.
    pub base: String,
    pub availability: String,
    pub state: String,
    pub feed_event: String,
    pub pet_visit_event: String,
    pub cmd_feed_now: String,
    pub cmd_feed_one: String,
    pub cmd_desiccant_reset: String,
    pub cmd_reboot: String,
    pub cmd_default_portions: String,
    pub cmd_indicator_led: String,
}

impl DeviceTopics {
    pub fn new(prefix: &str, device_id: &str) -> Self {
        let base = format!("{}/{}", prefix.trim_end_matches('/'), device_id);
        Self {
            availability: format!("{base}/availability"),
            state: format!("{base}/state"),
            feed_event: format!("{base}/event/feed"),
            pet_visit_event: format!("{base}/event/pet_visit"),
            cmd_feed_now: format!("{base}/cmd/feed_now"),
            cmd_feed_one: format!("{base}/cmd/feed_one"),
            cmd_desiccant_reset: format!("{base}/cmd/desiccant_reset"),
            cmd_reboot: format!("{base}/cmd/reboot"),
            cmd_default_portions: format!("{base}/cmd/default_portions"),
            cmd_indicator_led: format!("{base}/cmd/indicator_led"),
            base,
        }
    }

    pub fn command_topics(&self) -> [&str; 6] {
        [
            &self.cmd_feed_now,
            &self.cmd_feed_one,
            &self.cmd_desiccant_reset,
            &self.cmd_reboot,
            &self.cmd_default_portions,
            &self.cmd_indicator_led,
        ]
    }
}

pub fn build_discovery_messages(
    discovery_prefix: &str,
    prefix: &str,
    device_id: &str,
    device_name: &str,
    sw_version: &str,
    max_portions: u8,
) -> Vec<DiscoveryMessage> {
    let dp = discovery_prefix.trim_end_matches('/');
    let t = DeviceTopics::new(prefix, device_id);
    let device = json!({
        "identifiers": [device_id],
        "name": device_name,
        "manufacturer": "Oneisall (libre-nibbles)",
        "model": "PF11 Dual-Camera Pet Feeder",
        "sw_version": sw_version,
    });

    let mut out = Vec::with_capacity(27);

    let push = |out: &mut Vec<DiscoveryMessage>, component: &str, obj_id: &str, mut body: Value| {
        let obj = body
            .as_object_mut()
            .expect("discovery payload must be object");
        obj.insert(
            "unique_id".to_string(),
            json!(format!("{device_id}_{obj_id}")),
        );
        obj.insert("availability_topic".to_string(), json!(t.availability));
        obj.insert("payload_available".to_string(), json!("online"));
        obj.insert("payload_not_available".to_string(), json!("offline"));
        obj.insert("device".to_string(), device.clone());
        out.push(DiscoveryMessage {
            topic: format!("{dp}/{component}/{device_id}/{obj_id}/config"),
            payload: body.to_string(),
        });
    };

    // Buttons
    push(
        &mut out,
        "button",
        "feed_now",
        json!({
            "name": "Feed Now",
            "command_topic": t.cmd_feed_now,
            "payload_press": "PRESS",
            "icon": "mdi:food-drumstick",
        }),
    );
    push(
        &mut out,
        "button",
        "feed_one",
        json!({
            "name": "Feed 1 Portion",
            "command_topic": t.cmd_feed_one,
            "payload_press": "PRESS",
            "icon": "mdi:numeric-1-circle",
        }),
    );
    push(
        &mut out,
        "button",
        "reset_desiccant",
        json!({
            "name": "Reset Desiccant",
            "command_topic": t.cmd_desiccant_reset,
            "payload_press": "PRESS",
            "entity_category": "config",
            "icon": "mdi:water-off",
        }),
    );
    push(
        &mut out,
        "button",
        "reboot",
        json!({
            "name": "Reboot",
            "command_topic": t.cmd_reboot,
            "payload_press": "PRESS",
            "device_class": "restart",
            "entity_category": "config",
        }),
    );

    // Number
    push(
        &mut out,
        "number",
        "default_portions",
        json!({
            "name": "Default Feed Portions",
            "command_topic": t.cmd_default_portions,
            "state_topic": t.state,
            "value_template": "{{ value_json.default_portions }}",
            "min": 1,
            "max": max_portions,
            "step": 1,
            "mode": "box",
            "entity_category": "config",
            "icon": "mdi:counter",
        }),
    );

    // Switch
    push(
        &mut out,
        "switch",
        "indicator_led",
        json!({
            "name": "Status LED",
            "command_topic": t.cmd_indicator_led,
            "state_topic": t.state,
            "value_template": "{{ 'ON' if value_json.indicator_led else 'OFF' }}",
            "payload_on": "ON",
            "payload_off": "OFF",
            "entity_category": "config",
            "icon": "mdi:led-on",
        }),
    );

    // Sensors
    push(
        &mut out,
        "sensor",
        "feed_state",
        json!({
            "name": "Feed State",
            "state_topic": t.state,
            "value_template": "{{ value_json.feed_state }}",
            "icon": "mdi:state-machine",
        }),
    );
    push(
        &mut out,
        "sensor",
        "today_portions",
        json!({
            "name": "Today's Portions",
            "state_topic": t.state,
            "value_template": "{{ value_json.today_portions }}",
            "state_class": "total_increasing",
            "unit_of_measurement": "portions",
            "icon": "mdi:bowl-mix",
        }),
    );
    push(
        &mut out,
        "sensor",
        "last_feed_portions",
        json!({
            "name": "Last Feed Portions",
            "state_topic": t.state,
            "value_template": "{{ value_json.last_feed_portions }}",
            "unit_of_measurement": "portions",
            "icon": "mdi:bowl",
        }),
    );
    push(
        &mut out,
        "sensor",
        "last_feed_time",
        json!({
            "name": "Last Feed Time",
            "state_topic": t.state,
            "value_template": "{{ value_json.last_feed_iso }}",
            "device_class": "timestamp",
        }),
    );
    push(
        &mut out,
        "sensor",
        "desiccant_days_remaining",
        json!({
            "name": "Desiccant Days Remaining",
            "state_topic": t.state,
            "value_template": "{{ value_json.desiccant_days_remaining }}",
            "unit_of_measurement": "d",
            "entity_category": "diagnostic",
            "icon": "mdi:calendar-clock",
        }),
    );
    push(
        &mut out,
        "sensor",
        "fault_code",
        json!({
            "name": "Fault Code",
            "state_topic": t.state,
            "value_template": "{{ value_json.fault_bitmap }}",
            "entity_category": "diagnostic",
            "icon": "mdi:alert-circle-outline",
        }),
    );
    push(
        &mut out,
        "sensor",
        "wifi_rssi",
        json!({
            "name": "Wi-Fi RSSI",
            "state_topic": t.state,
            "value_template": "{{ value_json.wifi_rssi_dbm }}",
            "device_class": "signal_strength",
            "unit_of_measurement": "dBm",
            "state_class": "measurement",
            "entity_category": "diagnostic",
        }),
    );
    push(
        &mut out,
        "sensor",
        "uptime",
        json!({
            "name": "Uptime",
            "state_topic": t.state,
            "value_template": "{{ value_json.uptime_secs }}",
            "device_class": "duration",
            "unit_of_measurement": "s",
            "state_class": "total_increasing",
            "entity_category": "diagnostic",
        }),
    );
    push(
        &mut out,
        "sensor",
        "free_ram",
        json!({
            "name": "Free RAM",
            "state_topic": t.state,
            "value_template": "{{ value_json.mem_available_kb }}",
            "device_class": "data_size",
            "unit_of_measurement": "kB",
            "state_class": "measurement",
            "entity_category": "diagnostic",
        }),
    );

    // Binary sensors
    push(
        &mut out,
        "binary_sensor",
        "low_food",
        json!({
            "name": "Low Food",
            "state_topic": t.state,
            "value_template": "{{ 'ON' if value_json.low_food else 'OFF' }}",
            "payload_on": "ON",
            "payload_off": "OFF",
            "device_class": "problem",
        }),
    );
    push(
        &mut out,
        "binary_sensor",
        "fault_active",
        json!({
            "name": "Fault Active",
            "state_topic": t.state,
            "value_template": "{{ 'ON' if value_json.fault_active else 'OFF' }}",
            "payload_on": "ON",
            "payload_off": "OFF",
            "device_class": "problem",
            "entity_category": "diagnostic",
        }),
    );
    push(
        &mut out,
        "binary_sensor",
        "camera_rtsp_online",
        json!({
            "name": "Camera RTSP Online",
            "state_topic": t.state,
            "value_template": "{{ 'ON' if value_json.rtsp_online else 'OFF' }}",
            "payload_on": "ON",
            "payload_off": "OFF",
            "device_class": "connectivity",
            "entity_category": "diagnostic",
        }),
    );

    // Event
    push(
        &mut out,
        "event",
        "feed_completed",
        json!({
            "name": "Feed Completed",
            "state_topic": t.feed_event,
            "event_types": ["feed_completed"],
            "icon": "mdi:check-circle-outline",
        }),
    );

    // Phase 2: detection, food jam, eating duration, active faults, pet visit event
    push(
        &mut out,
        "binary_sensor",
        "motion",
        json!({
            "name": "Motion",
            "state_topic": t.state,
            "value_template": "{{ 'ON' if value_json.motion_active else 'OFF' }}",
            "payload_on": "ON",
            "payload_off": "OFF",
            "device_class": "motion",
        }),
    );
    push(
        &mut out,
        "binary_sensor",
        "pet_detected",
        json!({
            "name": "Pet Detected",
            "state_topic": t.state,
            "value_template": "{{ 'ON' if value_json.pet_detected else 'OFF' }}",
            "payload_on": "ON",
            "payload_off": "OFF",
            "device_class": "occupancy",
        }),
    );
    push(
        &mut out,
        "binary_sensor",
        "pet_eating",
        json!({
            "name": "Pet Eating",
            "state_topic": t.state,
            "value_template": "{{ 'ON' if value_json.pet_eating else 'OFF' }}",
            "payload_on": "ON",
            "payload_off": "OFF",
            "device_class": "occupancy",
        }),
    );
    push(
        &mut out,
        "binary_sensor",
        "sound_detected",
        json!({
            "name": "Sound Detected",
            "state_topic": t.state,
            "value_template": "{{ 'ON' if value_json.sound_active else 'OFF' }}",
            "payload_on": "ON",
            "payload_off": "OFF",
            "device_class": "sound",
        }),
    );
    push(
        &mut out,
        "binary_sensor",
        "food_jam",
        json!({
            "name": "Food Jam",
            "state_topic": t.state,
            "value_template": "{{ 'ON' if value_json.food_jam else 'OFF' }}",
            "payload_on": "ON",
            "payload_off": "OFF",
            "device_class": "problem",
        }),
    );
    push(
        &mut out,
        "sensor",
        "last_eating_duration",
        json!({
            "name": "Last Eating Duration",
            "state_topic": t.state,
            "value_template": "{{ value_json.last_eating_duration_secs }}",
            "device_class": "duration",
            "unit_of_measurement": "s",
            "icon": "mdi:timer-outline",
        }),
    );
    push(
        &mut out,
        "sensor",
        "active_faults",
        json!({
            "name": "Active Faults",
            "state_topic": t.state,
            "value_template": "{{ value_json.active_faults }}",
            "entity_category": "diagnostic",
            "icon": "mdi:alert-outline",
        }),
    );
    push(
        &mut out,
        "event",
        "pet_visit",
        json!({
            "name": "Pet Visit",
            "state_topic": t.pet_visit_event,
            "event_types": ["eating", "presence"],
            "icon": "mdi:cat",
        }),
    );

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_contains_all_required_entities_as_valid_json() {
        let msgs = build_discovery_messages(
            "homeassistant",
            "libre-nibbles",
            "pf11_aabbcc",
            "Oneisall PF11",
            "0.1.0",
            12,
        );
        assert_eq!(msgs.len(), 27);
        for msg in &msgs {
            let v: Value = serde_json::from_str(&msg.payload).expect("valid discovery JSON");
            assert!(v.get("unique_id").is_some());
            assert!(v.get("device").is_some());
            assert_eq!(
                v["availability_topic"],
                "libre-nibbles/pf11_aabbcc/availability"
            );
        }
        let topics: Vec<&str> = msgs.iter().map(|m| m.topic.as_str()).collect();
        for required in [
            "homeassistant/button/pf11_aabbcc/feed_now/config",
            "homeassistant/button/pf11_aabbcc/feed_one/config",
            "homeassistant/button/pf11_aabbcc/reset_desiccant/config",
            "homeassistant/button/pf11_aabbcc/reboot/config",
            "homeassistant/number/pf11_aabbcc/default_portions/config",
            "homeassistant/switch/pf11_aabbcc/indicator_led/config",
            "homeassistant/sensor/pf11_aabbcc/feed_state/config",
            "homeassistant/sensor/pf11_aabbcc/today_portions/config",
            "homeassistant/sensor/pf11_aabbcc/last_feed_portions/config",
            "homeassistant/sensor/pf11_aabbcc/last_feed_time/config",
            "homeassistant/sensor/pf11_aabbcc/desiccant_days_remaining/config",
            "homeassistant/sensor/pf11_aabbcc/fault_code/config",
            "homeassistant/sensor/pf11_aabbcc/wifi_rssi/config",
            "homeassistant/sensor/pf11_aabbcc/uptime/config",
            "homeassistant/sensor/pf11_aabbcc/free_ram/config",
            "homeassistant/binary_sensor/pf11_aabbcc/low_food/config",
            "homeassistant/binary_sensor/pf11_aabbcc/fault_active/config",
            "homeassistant/binary_sensor/pf11_aabbcc/camera_rtsp_online/config",
            "homeassistant/event/pf11_aabbcc/feed_completed/config",
            "homeassistant/binary_sensor/pf11_aabbcc/motion/config",
            "homeassistant/binary_sensor/pf11_aabbcc/pet_detected/config",
            "homeassistant/binary_sensor/pf11_aabbcc/pet_eating/config",
            "homeassistant/binary_sensor/pf11_aabbcc/sound_detected/config",
            "homeassistant/binary_sensor/pf11_aabbcc/food_jam/config",
            "homeassistant/sensor/pf11_aabbcc/last_eating_duration/config",
            "homeassistant/sensor/pf11_aabbcc/active_faults/config",
            "homeassistant/event/pf11_aabbcc/pet_visit/config",
        ] {
            assert!(topics.contains(&required), "missing topic {required}");
        }
    }
}
