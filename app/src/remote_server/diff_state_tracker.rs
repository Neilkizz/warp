//! Server-side diff state management.
//!
//! [`GlobalDiffStateModel`] manages per-(repo, mode) `LocalDiffStateModel` instances
//! and tracks which connections are subscribed to each. It is stored as a plain
//! struct on `ServerModel` (like `ServerBufferTracker` / `PendingFileOps`).

use std::collections::{HashMap, HashSet};

use warp_util::standardized_path::StandardizedPath;
use warpui::ModelHandle;

use crate::code_review::diff_state::{DiffMode, LocalDiffStateModel};

use super::protocol::RequestId;
use super::server_model::ConnectionId;

// ── Key type ────────────────────────────────────────────────────────

/// Composite key: each (repo, mode) gets its own `LocalDiffStateModel`.
#[derive(Hash, Eq, PartialEq, Clone, Debug)]
pub(super) struct DiffModelKey {
    pub repo_path: StandardizedPath,
    pub mode: DiffMode,
}

// ── Pending response tracker ────────────────────────────────────────

/// Tracks a `GetDiffState` request that arrived while the model was still loading.
/// The response is sent once `NewDiffsComputed` fires.
pub(super) struct PendingDiffStateResponse {
    pub request_id: RequestId,
    pub conn_id: ConnectionId,
}

// ── GlobalDiffStateModel ────────────────────────────────────────────

/// Manages the lifecycle of server-side `LocalDiffStateModel` instances and
/// per-connection subscription tracking.
///
/// A model is created when the first `GetDiffState` arrives for a given key
/// and dropped when the last connection unsubscribes (or disconnects).
pub(super) struct GlobalDiffStateModel {
    /// One model per (repo, mode). Mode is immutable — pinned at construction.
    states: HashMap<DiffModelKey, ModelHandle<LocalDiffStateModel>>,
    /// Per-connection set of subscribed keys.
    conn_to_keys: HashMap<ConnectionId, HashSet<DiffModelKey>>,
    /// Reverse index: per-key set of subscribed connections. Kept in sync with
    /// `conn_to_keys` so that subscriber lookups and push fan-out are O(1).
    key_to_conns: HashMap<DiffModelKey, HashSet<ConnectionId>>,
    /// Pending `GetDiffState` responses waiting for the model to finish loading.
    pending_responses: HashMap<DiffModelKey, Vec<PendingDiffStateResponse>>,
}

impl GlobalDiffStateModel {
    pub fn new() -> Self {
        Self {
            states: HashMap::new(),
            conn_to_keys: HashMap::new(),
            key_to_conns: HashMap::new(),
            pending_responses: HashMap::new(),
        }
    }

    // ── Model CRUD ──────────────────────────────────────────────────

    pub fn get_model(&self, key: &DiffModelKey) -> Option<&ModelHandle<LocalDiffStateModel>> {
        self.states.get(key)
    }

    pub fn insert_model(&mut self, key: DiffModelKey, model: ModelHandle<LocalDiffStateModel>) {
        self.states.insert(key, model);
    }

    /// Finds any model for the given repo path, regardless of mode.
    /// Used by `DiscardFiles` which operates on the working directory.
    pub fn find_model_for_repo(
        &self,
        repo_path: &StandardizedPath,
    ) -> Option<&ModelHandle<LocalDiffStateModel>> {
        self.states
            .iter()
            .find(|(key, _)| &key.repo_path == repo_path)
            .map(|(_, model)| model)
    }

    pub fn remove_model(&mut self, key: &DiffModelKey) {
        self.states.remove(key);
        self.key_to_conns.remove(key);
        self.pending_responses.remove(key);
    }

    // ── Connection subscription tracking ────────────────────────────

    /// Records that `conn_id` is subscribed to `key`.
    pub fn subscribe_connection(&mut self, key: DiffModelKey, conn_id: ConnectionId) {
        self.conn_to_keys
            .entry(conn_id)
            .or_default()
            .insert(key.clone());
        self.key_to_conns.entry(key).or_default().insert(conn_id);
    }

    /// Removes `conn_id`'s subscription for `key`.
    /// Returns `true` if the key has zero subscribers (caller should drop the model).
    pub fn unsubscribe_connection(&mut self, key: &DiffModelKey, conn_id: ConnectionId) -> bool {
        if let Some(keys) = self.conn_to_keys.get_mut(&conn_id) {
            keys.remove(key);
        }
        if let Some(conns) = self.key_to_conns.get_mut(key) {
            conns.remove(&conn_id);
            if conns.is_empty() {
                self.key_to_conns.remove(key);
                return true;
            }
        }
        !self.has_subscribers(key)
    }

    /// Removes all subscriptions for a disconnected connection.
    /// Returns the set of keys that are now orphaned (zero subscribers).
    pub fn deregister_connection(&mut self, conn_id: ConnectionId) -> Vec<DiffModelKey> {
        let keys = self.conn_to_keys.remove(&conn_id).unwrap_or_default();

        // Also remove any pending responses for this connection.
        for pending_list in self.pending_responses.values_mut() {
            pending_list.retain(|p| p.conn_id != conn_id);
        }

        keys.into_iter()
            .filter(|key| {
                if let Some(conns) = self.key_to_conns.get_mut(key) {
                    conns.remove(&conn_id);
                    if conns.is_empty() {
                        self.key_to_conns.remove(key);
                        return true;
                    }
                }
                false
            })
            .collect()
    }

    /// Returns `true` if at least one connection is subscribed to `key`.
    pub fn has_subscribers(&self, key: &DiffModelKey) -> bool {
        self.key_to_conns
            .get(key)
            .is_some_and(|conns| !conns.is_empty())
    }

    /// Returns the connection IDs subscribed to `key`.
    pub fn subscribed_connections(&self, key: &DiffModelKey) -> Vec<ConnectionId> {
        self.key_to_conns
            .get(key)
            .map(|conns| conns.iter().copied().collect())
            .unwrap_or_default()
    }

    // ── Pending response tracking ───────────────────────────────────

    /// Registers a pending `GetDiffState` response to be sent once the model loads.
    pub fn add_pending_response(
        &mut self,
        key: DiffModelKey,
        request_id: RequestId,
        conn_id: ConnectionId,
    ) {
        self.pending_responses
            .entry(key)
            .or_default()
            .push(PendingDiffStateResponse {
                request_id,
                conn_id,
            });
    }

    /// Drains all pending responses for `key`.
    pub fn take_pending_responses(&mut self, key: &DiffModelKey) -> Vec<PendingDiffStateResponse> {
        self.pending_responses.remove(key).unwrap_or_default()
    }
}
