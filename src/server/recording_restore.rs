//! Restores the controlled side's recording devices at the end of the sessions that changed them, to the values last
//! chosen outside RustDesk.
//!
//! `Misc.recording_device_control` changes Windows settings that outlive the connection: the default recording device
//! of each role (`eConsole`, `eMultimedia`, `eCommunications`), and the endpoint volume, "Listen to this device" and
//! Microphone Boost of a recording device. Each such setting has a `Setting`:
//! - `baseline`: the value it MUST have after the last owning session closes: its value before the first RustDesk
//!   change, replaced by every value chosen outside RustDesk (Sound settings, another application) afterwards;
//! - `expected`: the value RustDesk left it at;
//! - `owners`: the connections that changed it.
//!
//! `change()` runs a connection's changes under the `RECORD` lock: it first takes outside changes over
//! (`sync_external()`), records a new setting's `baseline`, runs the changes, then reads every touched setting back
//! into `expected`. A RustDesk change therefore never moves `baseline`.
//!
//! `sync_external()` (every `POLL`, before every change, at every close): a setting whose current value differs from
//! `expected` was changed outside RustDesk; its `baseline` and `expected` become the current value.
//!
//! `on_connection_closed()`: a setting without owners is set to its `baseline` (skipped when it already has it) and
//! forgotten.
//!
//! The record is written to `recording-restore.json` in the config directory on every change; `restore_leftover()`
//! (server start) closes every owner of a record left by a process that ended with sessions open.

use crate::server::virtual_microphone::{self, RecordingDeviceSettings};
use base::message_proto::RecordingDeviceControl;
use hbb_common::{config::Config, log};
use serde_derive::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, Once},
    time::Duration,
};

const FILE: &str = "recording-restore.json";
const POLL: Duration = Duration::from_secs(3);
const BOOST_EPSILON: f32 = 0.01;

#[derive(Clone, Serialize, Deserialize)]
struct Setting<T> {
    baseline: T,
    expected: T,
    owners: BTreeSet<i32>,
}

#[derive(Default, Serialize, Deserialize)]
struct Record {
    /// Role (`ERole.0`) → default recording endpoint id.
    defaults: BTreeMap<i32, Setting<String>>,
    /// Device name → volume and Listen.
    devices: BTreeMap<String, Setting<RecordingDeviceSettings>>,
    /// Device name → Microphone Boost, dB.
    boosts: BTreeMap<String, Setting<f32>>,
}

impl Record {
    fn is_empty(&self) -> bool {
        self.defaults.is_empty() && self.devices.is_empty() && self.boosts.is_empty()
    }
}

lazy_static::lazy_static! {
    static ref RECORD: Mutex<Record> = Mutex::new(Record::default());
}

static POLLER: Once = Once::new();

fn same_device(a: &RecordingDeviceSettings, b: &RecordingDeviceSettings) -> bool {
    a.volume == b.volume && a.listen == b.listen && a.listen_target_id.eq_ignore_ascii_case(&b.listen_target_id)
}

fn current_defaults() -> BTreeMap<i32, String> {
    virtual_microphone::default_recording_ids().into_iter().collect()
}

fn save(record: &Record) {
    let path = Config::path(FILE);
    if record.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    match serde_json::to_string(record) {
        Ok(s) => {
            if let Err(e) = std::fs::write(&path, s) {
                log::error!("recording restore: writing {path:?} failed: {e}");
            }
        }
        Err(e) => log::error!("recording restore: serializing failed: {e}"),
    }
}

/// Takes every setting changed outside RustDesk over into `baseline` and `expected`; returns whether one was.
fn sync_external(record: &mut Record) -> bool {
    let mut changed = false;
    if !record.defaults.is_empty() {
        let current = current_defaults();
        for (role, s) in record.defaults.iter_mut() {
            let Some(id) = current.get(role) else { continue };
            if !id.eq_ignore_ascii_case(&s.expected) {
                log::info!("recording restore: default recording device of role {role} changed outside RustDesk to {id}");
                s.baseline = id.clone();
                s.expected = id.clone();
                changed = true;
            }
        }
    }
    for (name, s) in record.devices.iter_mut() {
        // An absent device (unplugged) is not a change.
        let Some(cur) = virtual_microphone::recording_device_settings(name) else { continue };
        if !same_device(&cur, &s.expected) {
            log::info!("recording restore: \"{name}\" changed outside RustDesk to {cur:?}");
            s.baseline = cur.clone();
            s.expected = cur;
            changed = true;
        }
    }
    for (name, s) in record.boosts.iter_mut() {
        let Some(b) = crate::client::microphone_boost::get(name) else { continue };
        if (b.current - s.expected).abs() > BOOST_EPSILON {
            log::info!("recording restore: boost of \"{name}\" changed outside RustDesk to {} dB", b.current);
            s.baseline = b.current;
            s.expected = b.current;
            changed = true;
        }
    }
    changed
}

fn start_poller() {
    POLLER.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("recording-restore".to_owned())
            .spawn(|| loop {
                std::thread::sleep(POLL);
                let mut record = RECORD.lock().unwrap();
                if !record.is_empty() && sync_external(&mut record) {
                    save(&record);
                }
            });
    });
}

/// Runs `apply` (the changes of `c` by connection `conn_id`) so that it moves no setting's `baseline`.
pub fn change(conn_id: i32, c: &RecordingDeviceControl, apply: impl FnOnce()) {
    start_poller();
    let mut record = RECORD.lock().unwrap();
    sync_external(&mut record);
    if c.set_default {
        let current = current_defaults();
        for (role, id) in &current {
            record
                .defaults
                .entry(*role)
                .or_insert_with(|| {
                    log::info!("recording restore: conn {conn_id} records the default of role {role}: {id}");
                    Setting { baseline: id.clone(), expected: id.clone(), owners: BTreeSet::new() }
                })
                .owners
                .insert(conn_id);
        }
    }
    let touches_device = c.volume >= 0 || c.set_listen;
    if touches_device {
        if let Some(s) = record.devices.get_mut(&c.device) {
            s.owners.insert(conn_id);
        } else if let Some(cur) = virtual_microphone::recording_device_settings(&c.device) {
            log::info!("recording restore: conn {conn_id} records \"{}\" {cur:?}", c.device);
            record.devices.insert(
                c.device.clone(),
                Setting { baseline: cur.clone(), expected: cur, owners: BTreeSet::from([conn_id]) },
            );
        }
    }
    if c.set_boost {
        if let Some(s) = record.boosts.get_mut(&c.device) {
            s.owners.insert(conn_id);
        } else if let Some(b) = crate::client::microphone_boost::get(&c.device) {
            log::info!("recording restore: conn {conn_id} records boost of \"{}\" {} dB", c.device, b.current);
            record.boosts.insert(
                c.device.clone(),
                Setting { baseline: b.current, expected: b.current, owners: BTreeSet::from([conn_id]) },
            );
        }
    }
    apply();
    // What RustDesk left: read back, since the device rounds and clamps.
    if c.set_default {
        for (role, id) in current_defaults() {
            if let Some(s) = record.defaults.get_mut(&role) {
                s.expected = id;
            }
        }
    }
    if touches_device {
        if let (Some(s), Some(cur)) = (
            record.devices.get_mut(&c.device),
            virtual_microphone::recording_device_settings(&c.device),
        ) {
            s.expected = cur;
        }
    }
    if c.set_boost {
        if let (Some(s), Some(b)) = (record.boosts.get_mut(&c.device), crate::client::microphone_boost::get(&c.device)) {
            s.expected = b.current;
        }
    }
    save(&record);
}

/// `RecordingDeviceControl.keep` from connection `conn_id`: every recorded setting keeps its current value after the
/// sessions end; the record is emptied, and a later change records the then-current values again.
pub fn keep(conn_id: i32) {
    let mut record = RECORD.lock().unwrap();
    log::info!(
        "recording restore: conn {conn_id} keeps the current settings (defaults {}, devices {}, boosts {})",
        record.defaults.len(),
        record.devices.len(),
        record.boosts.len()
    );
    *record = Record::default();
    save(&record);
}

/// Restores the settings no other open connection changed, after connection `conn_id` closed.
pub fn on_connection_closed(conn_id: i32) {
    let mut record = RECORD.lock().unwrap();
    if record.is_empty() {
        return;
    }
    sync_external(&mut record);
    close_owner(&mut record, Some(conn_id));
    save(&record);
}

/// Removes `conn_id` (every owner for `None`) and restores the settings left without owners.
fn close_owner(record: &mut Record, conn_id: Option<i32>) {
    let release = |owners: &mut BTreeSet<i32>| {
        match conn_id {
            Some(id) => {
                owners.remove(&id);
            }
            None => owners.clear(),
        }
        owners.is_empty()
    };
    let mut roles = Vec::new();
    record.defaults.retain(|role, s| {
        if !release(&mut s.owners) {
            return true;
        }
        roles.push((*role, s.baseline.clone()));
        false
    });
    if !roles.is_empty() {
        let current = current_defaults();
        roles.retain(|(role, id)| current.get(role).map_or(true, |c| !c.eq_ignore_ascii_case(id)));
        if !roles.is_empty() {
            log::info!("recording restore: restoring default recording devices {roles:?}");
            virtual_microphone::set_default_recording_ids(&roles);
        }
    }
    let mut devices = Vec::new();
    record.devices.retain(|name, s| {
        if !release(&mut s.owners) {
            return true;
        }
        devices.push((name.clone(), s.baseline.clone()));
        false
    });
    for (name, baseline) in devices {
        let Some(cur) = virtual_microphone::recording_device_settings(&name) else {
            log::warn!("recording restore: \"{name}\" is not present, not restored");
            continue;
        };
        if let Some(volume) = baseline.volume {
            if cur.volume != Some(volume) {
                virtual_microphone::set_recording_volume(&name, volume);
            }
        }
        if cur.listen != baseline.listen || !cur.listen_target_id.eq_ignore_ascii_case(&baseline.listen_target_id) {
            virtual_microphone::set_listen_target_id(&name, baseline.listen, &baseline.listen_target_id);
        }
    }
    let mut boosts = Vec::new();
    record.boosts.retain(|name, s| {
        if !release(&mut s.owners) {
            return true;
        }
        boosts.push((name.clone(), s.baseline));
        false
    });
    for (name, db) in boosts {
        if let Some(b) = crate::client::microphone_boost::get(&name) {
            if (b.current - db).abs() > BOOST_EPSILON {
                crate::client::microphone_boost::set(&name, db);
            }
        }
    }
}

/// Closes every owner of a record a previous server process left (it ended with sessions that had changed settings).
pub fn restore_leftover() {
    let path = Config::path(FILE);
    let Ok(s) = std::fs::read_to_string(&path) else {
        return;
    };
    match serde_json::from_str::<Record>(&s) {
        Ok(leftover) => {
            log::info!("recording restore: closing the record of a previous server process");
            let mut record = RECORD.lock().unwrap();
            *record = leftover;
            sync_external(&mut record);
            close_owner(&mut record, None);
            save(&record);
        }
        Err(e) => {
            log::error!("recording restore: {path:?} unreadable: {e}");
            let _ = std::fs::remove_file(&path);
        }
    }
}
