//! Per-duel, acknowledged state baselines and lossless JSON Patch updates.
//! Only already-filtered model payloads enter this module.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Clone)]
pub struct StateSnapshot {
    pub revision: u64,
    pub value: Arc<Value>,
    /// Deck list and notes of this request, for recovery when a turn omitted
    /// them as unchanged. Top-level fields are merged into the tool result.
    pub reference: Option<Arc<Value>>,
}

impl std::fmt::Debug for StateSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateSnapshot")
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

impl StateSnapshot {
    pub fn tool_result(&self, arguments: &Value) -> Result<Value, &'static str> {
        if !arguments.as_object().is_some_and(|args| args.is_empty()) {
            return Err("场面读取工具不接受参数");
        }
        let mut result = json!({"revision":self.revision,"current_state":self.value.as_ref()});
        for (key, value) in self
            .reference
            .as_deref()
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if !matches!(key.as_str(), "revision" | "current_state") {
                result[key] = value.clone();
            }
        }
        if result.to_string().len() > 512 * 1024 {
            return Err("完整场面超过工具响应大小限制");
        }
        Ok(result)
    }
}

pub fn tool_definition() -> super::notebook::ToolDefinition {
    super::notebook::ToolDefinition {
        name: "duel_state_read",
        description: "Recover this request's complete, privacy-filtered duel snapshot and revision if the delta's base revision is missing, compacted or unclear. Omitted delta fields are unchanged, not missing. Before asking the user to resend omitted information, recover the base here. Adopt the returned current_state directly; do not reapply the patch. This is the same captured snapshot, not a new live sample. The result also carries the current deck and cached_deck_notes: use it when a turn omitted them as unchanged and the earlier copy is no longer available. No files or game actions are accessible.",
        input_schema: json!({"type":"object","properties":{},"required":[],"additionalProperties":false}),
    }
}

#[derive(Default)]
pub struct StateTracker {
    confirmed: Option<StateSnapshot>,
    issued_revision: u64,
}

pub struct Transmission {
    pub snapshot: StateSnapshot,
    /// Top-level request fields: either current_state + state_update, or just
    /// state_update with its patch. Deck, notes and query are added separately.
    pub fields: Value,
}

impl StateTracker {
    pub fn prepare(&mut self, state: &Value) -> Transmission {
        self.issued_revision += 1;
        let snapshot = StateSnapshot {
            revision: self.issued_revision,
            value: Arc::new(state.clone()),
            reference: None,
        };
        let full = json!({"current_state":state,"state_update":{"mode":"full","revision":snapshot.revision}});
        // Taking the baseline makes cancellation, failure and invalid replies
        // automatically require a fresh full snapshot on the next request.
        let fields = self.confirmed.take().map(|base| {
            let mut patch = Vec::new();
            diff(base.value.as_ref(), state, "", &mut patch, state.get("captured_at_unix_ms").is_some());
            let mut update = json!({"mode":"delta","base_revision":base.revision,"revision":snapshot.revision,"patch":patch});
            if let Some(time) = state.get("captured_at_unix_ms") { update["captured_at_unix_ms"] = time.clone(); }
            let delta = json!({"state_update":update});
            if delta.to_string().len() < full.to_string().len() { delta } else { full.clone() }
        }).unwrap_or(full);
        Transmission { snapshot, fields }
    }

    pub fn confirm(&mut self, snapshot: StateSnapshot) {
        if snapshot.revision == self.issued_revision {
            self.confirmed = Some(snapshot);
        }
    }
}

/// Whether this duel's conversation already holds the current deck list and
/// notes. Like the state baseline, only a successfully completed request
/// confirms it: cancellation, failure and invalid replies resend everything.
#[derive(Default)]
pub struct ReferenceTracker {
    confirmed: Option<String>,
}

impl ReferenceTracker {
    /// True when the deck and notes must be sent in full with this request.
    pub fn prepare(&mut self, fingerprint: &str) -> bool {
        self.confirmed.take().as_deref() != Some(fingerprint)
    }

    pub fn confirm(&mut self, fingerprint: String) {
        self.confirmed = Some(fingerprint);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Patch {
    Add { path: String, value: Value },
    Remove { path: String },
    Replace { path: String, value: Value },
}

fn child(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}

fn diff(before: &Value, after: &Value, path: &str, patch: &mut Vec<Patch>, skip_timestamp: bool) {
    if before == after {
        return;
    }
    match (before, after) {
        (Value::Object(old), Value::Object(new)) => {
            for key in old.keys().filter(|key| !new.contains_key(*key)) {
                patch.push(Patch::Remove {
                    path: child(path, key),
                });
            }
            for (key, value) in new {
                if path.is_empty() && skip_timestamp && key == "captured_at_unix_ms" {
                    continue;
                }
                let path = child(path, key);
                if let Some(previous) = old.get(key) {
                    diff(previous, value, &path, patch, false);
                } else {
                    patch.push(Patch::Add {
                        path,
                        value: value.clone(),
                    });
                }
            }
        }
        (Value::Array(old), Value::Array(new)) if new.is_empty() && old.len() > 1 => {
            patch.push(Patch::Replace {
                path: path.into(),
                value: after.clone(),
            });
        }
        (Value::Array(old), Value::Array(new)) if old.len() <= 256 && new.len() <= 256 => {
            // Preserve identical cards as anchors, so removing one extra-deck
            // card doesn't retransmit all cards shifted behind it. Duplicates
            // are handled by order, without assuming names are unique IDs.
            let mut lengths = vec![vec![0usize; new.len() + 1]; old.len() + 1];
            for i in (0..old.len()).rev() {
                for j in (0..new.len()).rev() {
                    lengths[i][j] = if old[i] == new[j] {
                        1 + lengths[i + 1][j + 1]
                    } else {
                        lengths[i + 1][j].max(lengths[i][j + 1])
                    };
                }
            }
            let (mut i, mut j) = (0, 0);
            let mut anchors = Vec::new();
            while i < old.len() && j < new.len() {
                if old[i] == new[j] {
                    anchors.push((i, j));
                    i += 1;
                    j += 1;
                } else if lengths[i + 1][j] >= lengths[i][j + 1] {
                    i += 1;
                } else {
                    j += 1;
                }
            }
            anchors.push((old.len(), new.len()));
            let (mut old_start, mut new_start, mut position) = (0, 0, 0);
            for (old_end, new_end) in anchors {
                let old_count = old_end - old_start;
                let new_count = new_end - new_start;
                let common = old_count.min(new_count);
                for k in 0..common {
                    diff(
                        &old[old_start + k],
                        &new[new_start + k],
                        &child(path, &(position + k).to_string()),
                        patch,
                        false,
                    );
                }
                for _ in common..old_count {
                    patch.push(Patch::Remove {
                        path: child(path, &(position + common).to_string()),
                    });
                }
                for k in common..new_count {
                    patch.push(Patch::Add {
                        path: child(path, &(position + k).to_string()),
                        value: new[new_start + k].clone(),
                    });
                }
                position += new_count + 1;
                old_start = old_end + 1;
                new_start = new_end + 1;
            }
        }
        _ => patch.push(Patch::Replace {
            path: path.into(),
            value: after.clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(mut value: Value, patch: &[Patch]) -> Value {
        for op in patch {
            let path = match op {
                Patch::Add { path, .. } | Patch::Replace { path, .. } | Patch::Remove { path } => {
                    path
                }
            };
            if path.is_empty() {
                match op {
                    Patch::Add { value: new, .. } | Patch::Replace { value: new, .. } => {
                        value = new.clone()
                    }
                    Patch::Remove { .. } => panic!("root removal"),
                }
                continue;
            }
            let (parent, key) = path.rsplit_once('/').unwrap();
            let key = key.replace("~1", "/").replace("~0", "~");
            let target = if parent.is_empty() {
                &mut value
            } else {
                value.pointer_mut(parent).unwrap()
            };
            match target {
                Value::Object(map) => match op {
                    Patch::Remove { .. } => {
                        assert!(map.remove(&key).is_some());
                    }
                    Patch::Add { value, .. } | Patch::Replace { value, .. } => {
                        map.insert(key, value.clone());
                    }
                },
                Value::Array(array) => {
                    let i = key.parse::<usize>().unwrap();
                    match op {
                        Patch::Remove { .. } => {
                            array.remove(i);
                        }
                        Patch::Add { value, .. } => array.insert(i, value.clone()),
                        Patch::Replace { value, .. } => array[i] = value.clone(),
                    }
                }
                _ => panic!("invalid patch parent"),
            }
        }
        value
    }

    #[test]
    fn reference_is_resent_until_confirmed_and_whenever_it_changes() {
        let mut tracker = ReferenceTracker::default();
        assert!(tracker.prepare("deck-a"));
        // The first request failed or was cancelled: nothing was confirmed.
        assert!(tracker.prepare("deck-a"));
        tracker.confirm("deck-a".into());
        assert!(!tracker.prepare("deck-a"));
        // An omitted reference still needs its own confirmation to stay omitted.
        assert!(tracker.prepare("deck-a"));
        tracker.confirm("deck-a".into());
        assert!(tracker.prepare("deck-b"), "updated notes are sent again");
    }

    #[test]
    fn recovery_tool_returns_the_reference_without_overriding_the_snapshot() {
        let mut tracker = StateTracker::default();
        let mut snapshot = tracker.prepare(&json!({"lp":8000})).snapshot;
        assert!(snapshot
            .tool_result(&json!({}))
            .unwrap()
            .get("deck")
            .is_none());
        snapshot.reference = Some(Arc::new(
            json!({"deck":{"main":[]},"cached_deck_notes":"notes","revision":99,"current_state":null}),
        ));
        let result = snapshot.tool_result(&json!({})).unwrap();
        assert_eq!(result["revision"], 1);
        assert_eq!(result["current_state"]["lp"], 8000);
        assert_eq!(result["cached_deck_notes"], "notes");
        assert!(result["deck"]["main"].is_array());
        assert!(snapshot.tool_result(&json!({"x":1})).is_err());
    }

    #[test]
    fn delta_round_trips_null_deleted_windows_and_empty_arrays() {
        let before = json!({"pending_chain_selection":{"options":[{"name":"A"}]},"my_hand":[1,2],"same":{"effect":"unchanged"},"a/b":{"~key":1},"unknown":true});
        let after =
            json!({"my_hand":[],"same":{"effect":"unchanged"},"a/b":{"~key":null},"unknown":null});
        let mut patch = vec![];
        diff(&before, &after, "", &mut patch, false);
        assert_eq!(apply(before, &patch), after);
        assert!(!serde_json::to_string(&patch).unwrap().contains("unchanged"));
    }

    #[test]
    fn arrays_preserve_order_duplicates_and_nested_field_changes() {
        let variants = vec![
            json!([]),
            json!([1]),
            json!([1, 1]),
            json!([1, 2, 1]),
            json!([2, 1, 2]),
            json!([null, 1]),
            json!([{"card":"A","same":"large text","face":true}]),
            json!([{"card":"A","same":"large text","face":false}]),
        ];
        for old in &variants {
            for new in &variants {
                let mut patch = vec![];
                diff(old, new, "", &mut patch, false);
                assert_eq!(apply(old.clone(), &patch), *new);
            }
        }
        let old = json!([{"card":"A","effect":"retained"},{"card":"B","effect":"retained"},{"card":"C","effect":"retained"}]);
        let new = json!([{"card":"A","effect":"retained"},{"card":"C","effect":"retained"}]);
        let mut patch = vec![];
        diff(&old, &new, "", &mut patch, false);
        assert_eq!(
            serde_json::to_value(&patch).unwrap(),
            json!([{"op":"remove","path":"/1"}])
        );
    }

    #[test]
    fn only_confirmed_requests_form_a_baseline_and_new_duels_start_full() {
        let mut tracker = StateTracker::default();
        let mut state = json!({"captured_at_unix_ms":1,"large_unchanged_card_text":"card effect ".repeat(100),"lp":8000});
        let first = tracker.prepare(&state);
        assert_eq!(first.fields["state_update"]["mode"], "full");
        tracker.confirm(first.snapshot);
        state["captured_at_unix_ms"] = 2.into();
        let same = tracker.prepare(&state);
        assert_eq!(same.fields["state_update"]["patch"], json!([]));
        assert!(same.fields.get("current_state").is_none());
        // A failed/cancelled request isn't confirmed; the next is authoritative.
        let retry = tracker.prepare(&state);
        assert_eq!(retry.fields["state_update"]["mode"], "full");
        tracker.confirm(same.snapshot); // Late acknowledgement cannot win.
        assert_eq!(
            tracker.prepare(&state).fields["state_update"]["mode"],
            "full"
        );
        assert_eq!(
            StateTracker::default().prepare(&state).fields["state_update"]["mode"],
            "full"
        );
    }

    #[test]
    fn generated_mixed_card_lists_reconstruct_exactly() {
        let mut seed = 7u64;
        let mut sample = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = (seed as usize >> 8) % 9;
            (0..len).map(|_| {
                seed=seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                json!({"name":format!("card-{}",(seed>>12)%5),"effect":"shared card text","face":(seed>>8)%2==0})
            }).collect::<Vec<_>>()
        };
        for _ in 0..1000 {
            let before = json!({"cards":sample()});
            let after = json!({"cards":sample()});
            let mut patch = vec![];
            diff(&before, &after, "", &mut patch, false);
            assert_eq!(apply(before, &patch), after);
        }
    }

    #[test]
    #[ignore = "Read two explicit saved audit snapshots and export their transmission difference"]
    fn export_audit_delta() {
        let read = |name| {
            serde_json::from_slice::<Value>(
                &std::fs::read(std::env::var_os(name).expect("explicit audit path")).unwrap(),
            )
            .unwrap()
        };
        let before = read("MD_COACH_STATE_BEFORE");
        let after = read("MD_COACH_STATE_AFTER");
        let mut tracker = StateTracker::default();
        let first = tracker.prepare(&before);
        tracker.confirm(first.snapshot);
        let next = tracker.prepare(&after);
        if next.fields["state_update"]["mode"] == "delta" {
            let patch: Vec<Patch> =
                serde_json::from_value(next.fields["state_update"]["patch"].clone()).unwrap();
            let mut restored = apply(before, &patch);
            restored["captured_at_unix_ms"] = after["captured_at_unix_ms"].clone();
            assert_eq!(restored, after);
        }
        let path = std::env::var_os("MD_COACH_STATE_DELTA_OUTPUT").expect("explicit output path");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        serde_json::to_writer_pretty(file, &next.fields).unwrap();
        println!(
            "full_state_bytes={}, transmitted_state_fields_bytes={}",
            after.to_string().len(),
            next.fields.to_string().len()
        );
    }
}
