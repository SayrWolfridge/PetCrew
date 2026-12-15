//! Private native enrollment. The hub mutex serializes lease loss, closure and ack.
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};

pub(super) const CAPABILITY: &str = "codex_native_start_v1";
pub(super) const BUDGET: Duration = Duration::from_millis(1500);
const MAX_ATTEMPTS: usize = 512;
const MAX_FILES: usize = MAX_ATTEMPTS * 4;

pub(super) fn hex(n: usize) -> String {
    let mut bytes = vec![0; n];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}
pub(super) fn canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
}
fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str, &'static str> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or("invalid_native_identity")
}
pub(super) fn start_key(child: &str, turn: &str) -> String {
    digest(&format!("native-start\0{child}\0{turn}"))
}

#[derive(Debug)]
struct Attempt {
    envelope: Value,
    deadline: Instant,
    closed: bool,
    ack: Option<Value>,
    sent: bool,
}
#[derive(Debug)]
pub(super) struct NativeState {
    pub epoch: String,
    pub lease: Option<String>,
    credential: Option<String>,
    attempts: HashMap<String, Attempt>,
    directory: Option<PathBuf>,
    #[cfg(test)]
    late_ack_and_failed_close: bool,
}
impl NativeState {
    pub fn load(directory: Option<PathBuf>) -> Self {
        Self {
            epoch: hex(16),
            lease: None,
            credential: None,
            attempts: HashMap::new(),
            directory,
            #[cfg(test)]
            late_ack_and_failed_close: false,
        }
    }
    fn path(&self, key: &str, suffix: &str) -> Result<PathBuf, &'static str> {
        if key.len() != 64
            || !key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid_start_id");
        }
        Ok(self
            .directory
            .as_ref()
            .ok_or("native_storage_unavailable")?
            .join(format!("{key}.{suffix}")))
    }
    fn save(&self, key: &str, value: &Value, suffix: &str) -> Result<(), &'static str> {
        #[cfg(test)]
        if self.late_ack_and_failed_close && suffix == "closed" {
            return Err("injected_close_failure");
        }
        let path = self.path(key, suffix)?;
        fs::create_dir_all(path.parent().unwrap()).map_err(|_| "native_storage_unavailable")?;
        // Immutable per-attempt records: publish only after file contents are flushed.
        let temporary = path.with_extension(format!("{}.tmp", hex(8)));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|_| "native_storage_unavailable")?;
        let result = (|| {
            f.write_all(&serde_json::to_vec(value).map_err(|_| "native_storage_unavailable")?)
                .map_err(|_| "native_storage_unavailable")?;
            f.sync_all().map_err(|_| "native_storage_unavailable")?;
            fs::rename(&temporary, &path).map_err(|_| "native_storage_unavailable")
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        #[cfg(test)]
        if self.late_ack_and_failed_close && suffix == "ack" {
            std::thread::sleep(BUDGET);
        }
        result
    }
    pub fn read(&self, key: &str) -> Result<Value, &'static str> {
        if self.path(key, "closed")?.exists() {
            return Err("native_attempt_closed");
        }
        // Durable pending is an admission barrier, including crash after a late ack
        // write when the later tombstone write fails. Timely commit removes it.
        if self.path(key, "pending")?.exists() {
            return Err("native_ack_pending");
        }
        if let Some(a) = self.attempts.get(key) {
            if a.closed {
                return Err("native_attempt_closed");
            }
            if let Some(ack) = &a.ack {
                return Ok(ack.clone());
            }
        }
        let path = self.path(key, "ack")?;
        if fs::metadata(&path).map_err(|_| "native_ack_missing")?.len() > 4096 {
            return Err("native_ack_invalid");
        }
        let value: Value =
            serde_json::from_slice(&fs::read(path).map_err(|_| "native_ack_missing")?)
                .map_err(|_| "native_ack_invalid")?;
        if !valid_ack(&value, key) {
            return Err("native_ack_invalid");
        }
        let prepared = self.path(key, "prepared")?;
        if fs::metadata(&prepared)
            .map_err(|_| "native_ack_invalid")?
            .len()
            > 4096
        {
            return Err("native_ack_invalid");
        }
        let expected: Value =
            serde_json::from_slice(&fs::read(prepared).map_err(|_| "native_ack_invalid")?)
                .map_err(|_| "native_ack_invalid")?;
        if expected != value {
            return Err("native_ack_invalid");
        }
        Ok(value)
    }
    pub fn acquire(&mut self) -> Result<(String, String), &'static str> {
        if self.lease.is_some() {
            return Err("native_consumer_busy");
        }
        let lease = hex(16);
        let credential = hex(32);
        self.lease = Some(lease.clone());
        self.credential = Some(credential.clone());
        Ok((lease, credential))
    }
    pub fn release(&mut self, lease: &str) {
        if self.lease.as_deref() != Some(lease) {
            return;
        }
        let pending: Vec<_> = self
            .attempts
            .iter()
            .filter(|(_, a)| a.ack.is_none() && !a.closed)
            .map(|(k, _)| k.clone())
            .collect();
        for key in pending {
            self.close(&key, "lease_lost");
        }
        self.lease = None;
        self.credential = None;
    }
    pub fn close(&mut self, key: &str, reason: &str) {
        if let Some(a) = self.attempts.get_mut(key) {
            if a.ack.is_some() || a.closed {
                return;
            }
            a.closed = true;
        }
        let _ = self.save(
            key,
            &json!({"status":"closed","reason":reason,"start_id":key}),
            "closed",
        );
    }
    pub fn begin(
        &mut self,
        request: &Value,
        relation: &crate::native_return_relation::VerifiedRelation,
        cursor: u64,
    ) -> Result<(String, Option<Value>), &'static str> {
        let child = text(request, "child_thread_id")?;
        let root = text(request, "root_session_id")?;
        let turn = text(request, "child_turn_id")?;
        let nonce = text(request, "request_nonce")?;
        if request["schema_version"] != 1
            || request["hook_event_name"] != "SubagentStart"
            || !canonical_uuid(child)
            || !canonical_uuid(root)
            || turn.is_empty()
            || turn.len() > 256
            || turn.chars().any(char::is_control)
            || nonce.len() != 32
            || !nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || relation.child_thread_id != child
            || relation.root_session_id != root
        {
            return Err("invalid_native_identity");
        }
        let key = start_key(child, turn);
        if let Ok(ack) = self.read(&key) {
            if ack["request_nonce"] != nonce {
                return Err("native_nonce_mismatch");
            }
            return Ok((key, Some(ack)));
        }
        if self.attempts.contains_key(&key)
            || self.path(&key, "pending")?.exists()
            || self.path(&key, "closed")?.exists()
        {
            return Err("native_attempt_closed");
        }
        let lease = self.lease.clone().ok_or("native_consumer_missing")?;
        if self.attempts.len() >= MAX_ATTEMPTS
            || self
                .directory
                .as_ref()
                .and_then(|d| fs::read_dir(d).ok())
                .is_some_and(|it| it.take(MAX_FILES + 1).count() >= MAX_FILES)
        {
            return Err("native_capacity_reached");
        }
        let now = Utc::now();
        let envelope = json!({"schema_version":1,"capability":CAPABILITY,"start_id":key,
            "attempt_id":hex(16),"core_epoch":self.epoch,"consumer_lease_id":lease,
            "child_thread_id":child,"parent_thread_id":relation.parent_thread_id,"root_session_id":root,
            "child_turn_id":turn,"child_session":format!("session:{}",digest(child)),
            "parent_session":format!("session:{}",digest(&relation.parent_thread_id)),
            "workspace":relation.parent_workspace,"proof_id":hex(32),"after_cursor":cursor,
            "verified_at":now.to_rfc3339(),"lease_expires_at":(now+chrono::Duration::milliseconds(1500)).to_rfc3339(),"request_nonce":nonce});
        let deadline = Instant::now() + BUDGET;
        self.save(&key, &envelope, "pending")?;
        self.attempts.insert(
            key.clone(),
            Attempt {
                envelope,
                deadline,
                closed: false,
                ack: None,
                sent: false,
            },
        );
        Ok((key, None))
    }
    pub fn next(&mut self, lease: &str) -> Option<Value> {
        if self.lease.as_deref() != Some(lease) {
            return None;
        }
        for a in self.attempts.values_mut() {
            if !a.closed && a.ack.is_none() && !a.sent && Instant::now() < a.deadline {
                a.sent = true;
                return Some(a.envelope.clone());
            }
        }
        None
    }
    pub fn relation_matches(
        &self,
        proposal: &Value,
        relation: &crate::native_return_relation::VerifiedRelation,
    ) -> bool {
        let Some(key) = proposal["start_id"].as_str() else {
            return false;
        };
        let Some(attempt) = self.attempts.get(key) else {
            return false;
        };
        attempt.envelope["child_thread_id"] == relation.child_thread_id
            && attempt.envelope["parent_thread_id"] == relation.parent_thread_id
            && attempt.envelope["root_session_id"] == relation.root_session_id
            && attempt.envelope["workspace"] == relation.parent_workspace
    }
    pub fn ack(
        &mut self,
        proposal: &Value,
        credential: &str,
        active: bool,
    ) -> Result<Value, &'static str> {
        if !self
            .credential
            .as_deref()
            .is_some_and(|v| super::constant_time_equal(v.as_bytes(), credential.as_bytes()))
        {
            return Err("native_lease_mismatch");
        }
        let lease = self.lease.clone().ok_or("native_lease_mismatch")?;
        let key = text(proposal, "start_id")?.to_owned();
        if let Ok(ack) = self.read(&key) {
            for k in [
                "attempt_id",
                "proof_id",
                "core_epoch",
                "consumer_lease_id",
                "child_thread_id",
                "parent_thread_id",
                "root_session_id",
                "child_turn_id",
                "binding_id",
                "prepared_at",
                "after_cursor",
                "baseline_digest",
                "request_nonce",
            ] {
                if ack[k] != proposal[k] {
                    return Err("native_ack_mismatch");
                }
            }
            return Ok(ack);
        }
        let a = self.attempts.get(&key).ok_or("native_attempt_missing")?;
        if a.closed || Instant::now() >= a.deadline || !active {
            self.close(&key, "expired_or_terminal");
            return Err("native_attempt_closed");
        }
        if a.envelope["consumer_lease_id"] != lease {
            return Err("native_lease_mismatch");
        }
        for k in [
            "schema_version",
            "start_id",
            "attempt_id",
            "proof_id",
            "core_epoch",
            "consumer_lease_id",
            "child_thread_id",
            "parent_thread_id",
            "root_session_id",
            "child_turn_id",
            "after_cursor",
            "request_nonce",
        ] {
            if proposal[k] != a.envelope[k] {
                return Err("native_ack_mismatch");
            }
        }
        let binding = text(proposal, "binding_id")?;
        let baseline = text(proposal, "baseline_digest")?;
        let prepared = DateTime::parse_from_rfc3339(text(proposal, "prepared_at")?)
            .map_err(|_| "native_ack_mismatch")?;
        let verified = DateTime::parse_from_rfc3339(text(&a.envelope, "verified_at")?)
            .map_err(|_| "native_ack_mismatch")?;
        if proposal["status"] != "durable_prepared"
            || binding.len() != 32
            || baseline.len() != 64
            || !binding
                .bytes()
                .chain(baseline.bytes())
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || prepared < verified
            || prepared > Utc::now()
        {
            return Err("native_ack_mismatch");
        }
        let mut ack = proposal.clone();
        ack["status"] = json!("acknowledged");
        ack["ack_id"] = json!(hex(32));
        ack["admitted_at"] = json!(Utc::now().to_rfc3339());
        ack["verified_at"] = a.envelope["verified_at"].clone();
        ack["lease_expires_at"] = a.envelope["lease_expires_at"].clone();
        // Pending marker survives crashes and forbids reopening. Only a flushed commit
        // witness, written after the deadline check, authorizes readback/reload.
        self.save(&key, &ack, "prepared")?;
        if Instant::now() >= self.attempts[&key].deadline {
            self.close(&key, "expired");
            return Err("native_attempt_closed");
        }
        self.save(&key, &ack, "ack")?;
        if Instant::now() >= self.attempts[&key].deadline {
            self.close(&key, "expired");
            return Err("native_attempt_closed");
        }
        // Ack bytes are durable and the monotonic deadline was checked. Publication
        // may lag that committed fact; an unremoved pending marker remains fail-closed.
        fs::remove_file(self.path(&key, "pending")?).map_err(|_| "native_storage_unavailable")?;
        self.attempts.get_mut(&key).unwrap().ack = Some(ack.clone());
        Ok(ack)
    }
    pub fn admits(&mut self, session: &str, turn: &str, completed: &str) -> bool {
        let Some(dir) = &self.directory else {
            return false;
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        entries
            .take(MAX_FILES)
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "ack"))
            .any(|e| {
                let path = e.path();
                let Some(key) = path.file_stem().and_then(|s| s.to_str()) else {
                    return false;
                };
                let Ok(ack) = self.read(key) else {
                    return false;
                };
                let child = ack["child_thread_id"].as_str().unwrap_or("");
                let expected = ack["child_turn_id"].as_str().unwrap_or("");
                let time = DateTime::parse_from_rfc3339(completed).ok();
                let prepared = ack["prepared_at"]
                    .as_str()
                    .and_then(|v| DateTime::parse_from_rfc3339(v).ok());
                session == format!("session:{}", digest(child))
                    && turn == format!("turn:{}", digest(expected))
                    && time.zip(prepared).is_some_and(|(t, p)| t >= p)
            })
    }
}

fn valid_ack(v: &Value, key: &str) -> bool {
    let hex_field = |name: &str, n: usize| {
        v[name].as_str().is_some_and(|x| {
            x.len() == n
                && x.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    };
    let child = v["child_thread_id"].as_str().unwrap_or("");
    let parent = v["parent_thread_id"].as_str().unwrap_or("");
    let root = v["root_session_id"].as_str().unwrap_or("");
    let turn = v["child_turn_id"].as_str().unwrap_or("");
    let time = |k: &str| {
        v[k].as_str()
            .and_then(|x| DateTime::parse_from_rfc3339(x).ok())
    };
    let ordering = time("verified_at")
        .zip(time("prepared_at"))
        .zip(time("admitted_at"))
        .zip(time("lease_expires_at"))
        .is_some_and(|(((verified, prepared), admitted), deadline)| {
            verified <= prepared && prepared <= admitted && admitted < deadline
        });
    v["schema_version"] == 1
        && v["status"] == "acknowledged"
        && v["start_id"] == key
        && canonical_uuid(child)
        && canonical_uuid(parent)
        && canonical_uuid(root)
        && child != parent
        && child != root
        && !turn.is_empty()
        && turn.len() <= 256
        && !turn.chars().any(char::is_control)
        && start_key(child, turn) == key
        && [
            "attempt_id",
            "core_epoch",
            "consumer_lease_id",
            "binding_id",
            "request_nonce",
        ]
        .iter()
        .all(|k| hex_field(k, 32))
        && ["proof_id", "ack_id", "baseline_digest"]
            .iter()
            .all(|k| hex_field(k, 64))
        && v["after_cursor"].as_u64().is_some()
        && ordering
}

#[cfg(test)]
mod tests {
    use super::*;
    const CHILD: &str = "11111111-1111-7111-8111-111111111111";
    const PARENT: &str = "22222222-2222-7222-8222-222222222222";
    const ROOT: &str = "33333333-3333-7333-8333-333333333333";
    fn fixture() -> (NativeState, PathBuf, String, String, Value) {
        let dir = std::env::temp_dir().join(format!("petcrew-native-wire-{}", hex(8)));
        fs::create_dir_all(&dir).unwrap();
        let mut state = NativeState::load(Some(dir.clone()));
        let (lease, credential) = state.acquire().unwrap();
        let request = json!({"schema_version":1,"hook_event_name":"SubagentStart","child_thread_id":CHILD,"root_session_id":ROOT,"child_turn_id":"turn-1","request_nonce":"f".repeat(32)});
        let relation = crate::native_return_relation::VerifiedRelation {
            child_thread_id: CHILD.into(),
            parent_thread_id: PARENT.into(),
            root_session_id: ROOT.into(),
            parent_workspace: dir.to_string_lossy().into_owned(),
            ancestry_depth: 2,
        };
        let (key, _) = state.begin(&request, &relation, 7).unwrap();
        let envelope = state.next(&lease).unwrap();
        let mut proposal = envelope.clone();
        proposal["binding_id"] = json!("a".repeat(32));
        proposal["prepared_at"] = json!(Utc::now().to_rfc3339());
        proposal["baseline_digest"] = json!("b".repeat(64));
        proposal["status"] = json!("durable_prepared");
        (state, dir, key, credential, proposal)
    }
    #[test]
    fn native_ack_success_duplicate_and_reload() {
        let (mut s, dir, key, credential, p) = fixture();
        assert!(s.read(&key).is_err());
        let ack = s.ack(&p, &credential, true).unwrap();
        assert_eq!(ack, s.ack(&p, &credential, true).unwrap());
        assert_eq!(
            ack,
            NativeState::load(Some(dir.clone())).read(&key).unwrap()
        );
        assert!(s.admits(
            &format!("session:{}", digest(CHILD)),
            &format!("turn:{}", digest("turn-1")),
            &Utc::now().to_rfc3339()
        ));
        assert!(!s.admits(
            &format!("session:{}", digest(CHILD)),
            &format!("turn:{}", digest("turn-2")),
            &Utc::now().to_rfc3339()
        ));
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn native_wrong_identity_and_credential_have_zero_ack() {
        let (mut s, dir, key, c, p) = fixture();
        assert!(s.acquire().is_err());
        assert!(s.ack(&p, "wrong", true).is_err());
        for k in [
            "request_nonce",
            "consumer_lease_id",
            "core_epoch",
            "child_turn_id",
            "parent_thread_id",
            "root_session_id",
            "attempt_id",
            "proof_id",
            "after_cursor",
        ] {
            let mut bad = p.clone();
            bad[k] = json!("wrong");
            assert!(s.ack(&bad, &c, true).is_err());
            assert!(s.read(&key).is_err());
        }
        assert!(s.ack(&p, &c, true).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn native_deadline_equality_and_terminal_close_irreversibly() {
        let (mut s, dir, key, c, p) = fixture();
        s.attempts.get_mut(&key).unwrap().deadline = Instant::now();
        assert!(s.ack(&p, &c, true).is_err());
        assert!(s.read(&key).is_err());
        assert!(NativeState::load(Some(dir.clone())).read(&key).is_err());
        fs::remove_dir_all(dir).unwrap();
        let (mut s, dir, key, c, p) = fixture();
        assert!(s.ack(&p, &c, false).is_err());
        assert!(s.ack(&p, &c, true).is_err());
        assert!(s.read(&key).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn native_cancel_lease_loss_and_epoch_reload_pending_zero_authority() {
        let (mut s, dir, key, c, p) = fixture();
        let lease = s.lease.clone().unwrap();
        s.release(&lease);
        assert!(s.ack(&p, &c, true).is_err());
        assert!(s.read(&key).is_err());
        fs::remove_dir_all(dir).unwrap();
        let (mut s, dir, key, c, p) = fixture();
        s.close(&key, "request_cancelled");
        assert!(s.ack(&p, &c, true).is_err());
        assert!(s.read(&key).is_err());
        fs::remove_dir_all(dir).unwrap();
        let (s, dir, key, _, _) = fixture();
        drop(s);
        assert!(NativeState::load(Some(dir.clone())).read(&key).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn native_late_ack_failed_tombstone_crash_keeps_pending_barrier() {
        let (mut s, dir, key, c, p) = fixture();
        s.late_ack_and_failed_close = true;
        assert!(s.ack(&p, &c, true).is_err());
        assert!(s.path(&key, "ack").unwrap().exists());
        assert!(s.path(&key, "pending").unwrap().exists());
        assert!(!s.path(&key, "closed").unwrap().exists());
        drop(s);
        let mut loaded = NativeState::load(Some(dir.clone()));
        assert!(loaded.read(&key).is_err());
        assert!(!loaded.admits(
            &format!("session:{}", digest(CHILD)),
            &format!("turn:{}", digest("turn-1")),
            &Utc::now().to_rfc3339()
        ));
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn native_persisted_schema_size_and_nonce_gates() {
        let (mut s, dir, key, c, p) = fixture();
        let mut ack = s.ack(&p, &c, true).unwrap();
        drop(s);
        let loaded = NativeState::load(Some(dir.clone()));
        ack["parent_thread_id"] = json!(CHILD);
        fs::write(
            loaded.path(&key, "ack").unwrap(),
            serde_json::to_vec(&ack).unwrap(),
        )
        .unwrap();
        assert!(loaded.read(&key).is_err());
        fs::write(loaded.path(&key, "ack").unwrap(), vec![b' '; 4097]).unwrap();
        assert!(loaded.read(&key).is_err());
        assert!(loaded.read("../escape").is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
