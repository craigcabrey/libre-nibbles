pub mod discovery;

use std::time::Duration;

use rumqttc::{AsyncClient, Event, Incoming, LastWill, MqttOptions, QoS};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info, warn};

use crate::mcu::CommandHandle;
use crate::ntp;
use crate::state::{SharedState, StateEvent};

use self::discovery::{build_discovery_messages, DeviceTopics};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MqttCommandAction {
    FeedNow,
    FeedOne,
    ResetDesiccant,
    Reboot,
    SetDefaultPortions(u8),
    SetIndicatorLed(bool),
}

/// Pure helper deciding what action to take for an incoming MQTT publish.
/// Strictly ignores retained messages to prevent surprise feeds on reconnect.
pub fn parse_command_publish(
    topics: &DeviceTopics,
    topic: &str,
    payload: &[u8],
    retain: bool,
    max_portions: u8,
) -> Option<MqttCommandAction> {
    if retain {
        return None;
    }
    let text = std::str::from_utf8(payload).ok()?.trim();
    if topic == topics.cmd_feed_now {
        return Some(MqttCommandAction::FeedNow);
    }
    if topic == topics.cmd_feed_one {
        return Some(MqttCommandAction::FeedOne);
    }
    if topic == topics.cmd_desiccant_reset {
        return Some(MqttCommandAction::ResetDesiccant);
    }
    if topic == topics.cmd_reboot {
        return Some(MqttCommandAction::Reboot);
    }
    if topic == topics.cmd_default_portions {
        let parsed = text.parse::<f64>().ok()?;
        let rounded = parsed.round();
        if !(1.0..=(max_portions as f64)).contains(&rounded) {
            return None;
        }
        return Some(MqttCommandAction::SetDefaultPortions(rounded as u8));
    }
    if topic == topics.cmd_indicator_led {
        return match text.to_ascii_uppercase().as_str() {
            "ON" | "TRUE" | "1" => Some(MqttCommandAction::SetIndicatorLed(true)),
            "OFF" | "FALSE" | "0" => Some(MqttCommandAction::SetIndicatorLed(false)),
            _ => None,
        };
    }
    None
}

async fn publish_discovery_and_online(
    client: &AsyncClient,
    shared: &SharedState,
    topics: &DeviceTopics,
    device_id: &str,
) {
    let cfg = &shared.config;
    let msgs = build_discovery_messages(
        &cfg.mqtt.discovery_prefix,
        &cfg.mqtt.prefix,
        device_id,
        &cfg.device_name,
        env!("CARGO_PKG_VERSION"),
        cfg.max_portions,
    );
    for msg in msgs {
        if let Err(e) = client
            .publish(msg.topic, QoS::AtLeastOnce, true, msg.payload)
            .await
        {
            warn!(error = %e, "failed to publish HA discovery message");
        }
    }
    let _ = client
        .publish(&topics.availability, QoS::AtLeastOnce, true, "online")
        .await;
    publish_state(client, shared, topics).await;
}

async fn publish_state(client: &AsyncClient, shared: &SharedState, topics: &DeviceTopics) {
    let payload = {
        let st = shared.state.read().await;
        let last_feed_iso = st
            .last_feed_unix
            .map(|ts| shared.tz.local_from_unix(ts as i64).format_iso_local());
        let active_faults = if st.faults.is_empty() {
            "none".to_string()
        } else {
            st.faults.join(", ")
        };
        json!({
            "feed_state": st.feed_state,
            "today_portions": st.today_portions,
            "last_feed_portions": st.last_feed_portions,
            "last_feed_iso": last_feed_iso,
            "default_portions": st.default_portions,
            "indicator_led": st.indicator_led,
            "desiccant_days_remaining": st.desiccant_days_remaining,
            "fault_bitmap": st.fault_bitmap,
            "faults": st.faults,
            "active_faults": active_faults,
            "food_jam": st.food_jam,
            "low_food": st.low_food,
            "fault_active": st.fault_active,
            "motion_active": st.detection.motion_active,
            "pet_detected": st.detection.pet_detected,
            "pet_eating": st.detection.pet_eating,
            "sound_active": st.detection.sound_active,
            "last_eating_duration_secs": st.detection.last_eating_duration_secs,
            "pet_visits_today": st.detection.pet_visits_today,
            "wifi_rssi_dbm": st.sysinfo.wifi_rssi_dbm,
            "uptime_secs": st.sysinfo.uptime_secs,
            "mem_available_kb": st.sysinfo.mem_available_kb,
            "rtsp_online": st.camera.rtsp_online,
            "mcu_connected": st.mcu_connected,
        })
        .to_string()
    };
    if let Err(e) = client
        .publish(&topics.state, QoS::AtMostOnce, true, payload)
        .await
    {
        warn!(error = %e, "failed to publish MQTT state");
    }
}

async fn handle_action(action: MqttCommandAction, shared: &SharedState, mcu: &CommandHandle) {
    match action {
        MqttCommandAction::FeedNow => {
            let portions = shared.state.read().await.default_portions;
            let _ = mcu.feed(portions, "mqtt", false).await;
        }
        MqttCommandAction::FeedOne => {
            let _ = mcu.feed(1, "mqtt", false).await;
        }
        MqttCommandAction::ResetDesiccant => {
            {
                let mut st = shared.state.write().await;
                st.desiccant_reset_unix = ntp::now_unix_secs();
                st.desiccant_days_remaining = st.desiccant_interval_days;
            }
            let _ = shared.persist().await;
            shared.emit(StateEvent::StateUpdated);
            info!("desiccant timer reset via MQTT");
        }
        MqttCommandAction::Reboot => {
            warn!("reboot requested via MQTT");
            trigger_system_reboot();
        }
        MqttCommandAction::SetDefaultPortions(val) => {
            {
                let mut st = shared.state.write().await;
                st.default_portions = val.clamp(1, shared.config.max_portions);
            }
            let _ = shared.persist().await;
            shared.emit(StateEvent::StateUpdated);
        }
        MqttCommandAction::SetIndicatorLed(on) => {
            if let Err(e) = mcu.set_indicator_led(on).await {
                warn!(error = %e, "failed to set indicator LED from MQTT");
            }
        }
    }
}

pub fn trigger_system_reboot() {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("/sbin/reboot")
            .spawn()
            .or_else(|_| std::process::Command::new("reboot").spawn());
    }
}

pub async fn run_mqtt(shared: SharedState, mcu: CommandHandle) {
    if !shared.config.mqtt.enabled {
        info!("MQTT disabled in config; skipping broker loop");
        return;
    }

    let device_id = shared.state.read().await.device_id.clone();
    let cfg = &shared.config.mqtt;
    let client_id = cfg
        .client_id
        .clone()
        .unwrap_or_else(|| format!("libre-nibbles-{device_id}"));
    let topics = DeviceTopics::new(&cfg.prefix, &device_id);
    let birth_topic = format!("{}/status", cfg.discovery_prefix.trim_end_matches('/'));

    let mut opts = MqttOptions::new(client_id, &cfg.host, cfg.port);
    opts.set_keep_alive(Duration::from_secs(cfg.keep_alive_secs));
    opts.set_last_will(LastWill::new(
        &topics.availability,
        "offline",
        QoS::AtLeastOnce,
        true,
    ));
    if let (Some(user), pass) = (&cfg.username, cfg.password.as_deref().unwrap_or("")) {
        opts.set_credentials(user, pass);
    }

    let (client, mut eventloop) = AsyncClient::new(opts, 64);
    let mut state_rx = shared.events.subscribe();
    let mut periodic_pub = tokio::time::interval(Duration::from_secs(30));

    loop {
        tokio::select! {
            ev = eventloop.poll() => {
                match ev {
                    Ok(Event::Incoming(Incoming::ConnAck(_))) => {
                        info!(host = %cfg.host, port = cfg.port, "MQTT connected");
                        shared.state.write().await.mqtt_connected = true;
                        for cmd_topic in topics.command_topics() {
                            let _ = client.subscribe(cmd_topic, QoS::AtLeastOnce).await;
                        }
                        let _ = client.subscribe(&birth_topic, QoS::AtLeastOnce).await;
                        publish_discovery_and_online(&client, &shared, &topics, &device_id).await;
                    }
                    Ok(Event::Incoming(Incoming::Publish(pub_msg))) => {
                        if pub_msg.topic == birth_topic {
                            if let Ok(s) = std::str::from_utf8(&pub_msg.payload) {
                                if s.trim().eq_ignore_ascii_case("online") {
                                    info!("Home Assistant birth message received; republishing discovery");
                                    publish_discovery_and_online(&client, &shared, &topics, &device_id).await;
                                }
                            }
                            continue;
                        }
                        if pub_msg.retain {
                            debug!(topic = %pub_msg.topic, "ignoring retained MQTT command message");
                            continue;
                        }
                        if let Some(action) = parse_command_publish(
                            &topics,
                            &pub_msg.topic,
                            &pub_msg.payload,
                            pub_msg.retain,
                            shared.config.max_portions,
                        ) {
                            handle_action(action, &shared, &mcu).await;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if shared.state.read().await.mqtt_connected {
                            warn!(error = %e, "MQTT disconnected; retrying");
                            shared.state.write().await.mqtt_connected = false;
                        }
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                }
            }
            ev = state_rx.recv() => {
                match ev {
                    Ok(StateEvent::FeedCompleted { portions, source, ts_unix }) => {
                        let ev_payload = json!({
                            "event_type": "feed_completed",
                            "portions": portions,
                            "source": source,
                            "ts_unix": ts_unix,
                        }).to_string();
                        let _ = client.publish(&topics.feed_event, QoS::AtMostOnce, false, ev_payload).await;
                        publish_state(&client, &shared, &topics).await;
                    }
                    Ok(StateEvent::PetVisitCompleted { mode, duration_secs, ts_unix }) => {
                        let ev_payload = json!({
                            "event_type": mode,
                            "duration_secs": duration_secs,
                            "ts_unix": ts_unix,
                        }).to_string();
                        let _ = client.publish(&topics.pet_visit_event, QoS::AtMostOnce, false, ev_payload).await;
                        publish_state(&client, &shared, &topics).await;
                    }
                    Ok(_) => {
                        if shared.state.read().await.mqtt_connected {
                            publish_state(&client, &shared, &topics).await;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        if shared.state.read().await.mqtt_connected {
                            publish_state(&client, &shared, &topics).await;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            _ = periodic_pub.tick() => {
                if shared.state.read().await.mqtt_connected {
                    publish_state(&client, &shared, &topics).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_retained_commands_and_parses_live_commands() {
        let topics = DeviceTopics::new("libre-nibbles", "pf11_aabbcc");

        // Retained messages MUST be ignored.
        assert_eq!(
            parse_command_publish(&topics, &topics.cmd_feed_now, b"PRESS", true, 12),
            None
        );
        assert_eq!(
            parse_command_publish(&topics, &topics.cmd_feed_one, b"PRESS", true, 12),
            None
        );
        assert_eq!(
            parse_command_publish(&topics, &topics.cmd_indicator_led, b"OFF", true, 12),
            None
        );

        // Live commands parse properly.
        assert_eq!(
            parse_command_publish(&topics, &topics.cmd_feed_now, b"PRESS", false, 12),
            Some(MqttCommandAction::FeedNow)
        );
        assert_eq!(
            parse_command_publish(&topics, &topics.cmd_default_portions, b"4", false, 12),
            Some(MqttCommandAction::SetDefaultPortions(4))
        );
        assert_eq!(
            parse_command_publish(&topics, &topics.cmd_default_portions, b"99", false, 12),
            None
        );
        assert_eq!(
            parse_command_publish(&topics, &topics.cmd_indicator_led, b"ON", false, 12),
            Some(MqttCommandAction::SetIndicatorLed(true))
        );
        assert_eq!(
            parse_command_publish(&topics, &topics.cmd_indicator_led, b"off", false, 12),
            Some(MqttCommandAction::SetIndicatorLed(false))
        );
    }
}
