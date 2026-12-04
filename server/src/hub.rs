use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicU64, Ordering},
};

use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::auth::Principal;

pub enum Out {
    Msg(String),
    Close,
}

/// Messages a socket may have queued. A client that stops reading is dropped rather than letting its queue grow.
const QUEUE: usize = 1024;

type Tx = mpsc::Sender<Out>;

/// Queues `msg`; false when the connection is gone or too far behind (the caller then drops it).
fn push(tx: &Tx, msg: Out) -> bool {
    tx.try_send(msg).is_ok()
}

struct Device {
    conn: u64,
    tx: Tx,
    /// Screens this node watches through control/confidence assignments (it does not play them).
    subs: HashSet<String>,
}

struct UserConn {
    principal: Principal,
    tx: Tx,
}

#[derive(Default)]
pub struct Hub {
    devices: Mutex<HashMap<String, Device>>,
    users: Mutex<HashMap<u64, UserConn>>,
    next: AtomicU64,
    /// Node connections dropped for falling behind; their socket task still has to unregister.
    overflowed: Mutex<HashSet<u64>>,
}

impl Hub {
    /// One socket per node; it serves every screen of that node.
    pub fn register_node(&self, node_id: &str) -> (u64, mpsc::Receiver<Out>) {
        let conn = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(QUEUE);
        let old = self.devices.lock().insert(
            node_id.to_string(),
            Device {
                conn,
                tx,
                subs: HashSet::new(),
            },
        );
        if let Some(old) = old {
            let _ = push(&old.tx, Out::Close);
        }
        (conn, rx)
    }

    pub fn unregister_node(&self, node_id: &str, conn: u64) -> bool {
        // A connection dropped for falling behind is already out of the map. Its node is offline only if it has not
        // reconnected since; a newer socket must not be reported offline.
        if self.overflowed.lock().remove(&conn) {
            return !self.devices.lock().contains_key(node_id);
        }
        let mut devices = self.devices.lock();
        if devices.get(node_id).is_some_and(|d| d.conn == conn) {
            devices.remove(node_id);
            true
        } else {
            false
        }
    }

    pub fn is_online(&self, node_id: &str) -> bool {
        self.devices.lock().contains_key(node_id)
    }

    /// (connected nodes, connected user sockets), for metrics.
    pub fn counts(&self) -> (usize, usize) {
        (self.devices.lock().len(), self.users.lock().len())
    }

    pub fn online_nodes(&self) -> Vec<String> {
        self.devices.lock().keys().cloned().collect()
    }

    pub fn send_node(&self, node_id: &str, msg: &Value) -> bool {
        let mut devices = self.devices.lock();
        let ok = match devices.get(node_id) {
            Some(d) => push(&d.tx, Out::Msg(msg.to_string())),
            None => return false,
        };
        if !ok {
            self.drop_node(&mut devices, node_id);
        }
        ok
    }

    /// Removes a node connection that is gone or hopelessly behind. Dropping its sender ends its socket task.
    fn drop_node(&self, devices: &mut HashMap<String, Device>, node_id: &str) {
        if let Some(d) = devices.remove(node_id) {
            tracing::warn!(node_id, "dropping a node socket that stopped reading");
            self.overflowed.lock().insert(d.conn);
        }
    }

    /// Replaces the screens a node watches. Returns the previous set, or `None` when the node is offline.
    pub fn set_subscriptions(
        &self,
        node_id: &str,
        screens: HashSet<String>,
    ) -> Option<HashSet<String>> {
        self.devices
            .lock()
            .get_mut(node_id)
            .map(|d| std::mem::replace(&mut d.subs, screens))
    }

    /// Sends `msg` to every online node watching `screen_id`, except `except` (the node that plays it).
    pub fn send_subscribers(&self, screen_id: &str, except: Option<&str>, msg: &Value) {
        let text = msg.to_string();
        let mut devices = self.devices.lock();
        let stuck: Vec<String> = devices
            .iter()
            .filter(|(id, d)| {
                d.subs.contains(screen_id)
                    && except != Some(id.as_str())
                    && !push(&d.tx, Out::Msg(text.clone()))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stuck {
            self.drop_node(&mut devices, &id);
        }
    }

    pub fn close_node(&self, node_id: &str) {
        if let Some(d) = self.devices.lock().get(node_id) {
            let _ = push(&d.tx, Out::Close);
        }
    }

    pub fn register_user(&self, principal: Principal) -> (u64, mpsc::Receiver<Out>) {
        let conn = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(QUEUE);
        self.users.lock().insert(conn, UserConn { principal, tx });
        (conn, rx)
    }

    /// Registers a user socket unless the person already holds `max` (count and insert under one lock). An API key
    /// counts towards its maker, so a person's own sessions and all their keys share this cap.
    pub fn try_register_user(
        &self,
        principal: Principal,
        max: usize,
    ) -> Option<(u64, mpsc::Receiver<Out>)> {
        let mut users = self.users.lock();
        let person = principal.person();
        if users
            .values()
            .filter(|u| u.principal.person() == person)
            .count()
            >= max
        {
            return None;
        }
        let conn = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(QUEUE);
        users.insert(conn, UserConn { principal, tx });
        Some((conn, rx))
    }

    pub fn unregister_user(&self, conn: u64) {
        self.users.lock().remove(&conn);
    }

    /// Closes every socket of one subject (a revoked API key). A socket whose queue is full cannot take the Close
    /// message, so it is dropped outright, which ends it too.
    pub fn close_subject(&self, subject: &str) {
        self.users.lock().retain(|_, u| {
            if u.principal.subject == subject {
                let _ = push(&u.tx, Out::Close);
                false
            } else {
                true
            }
        });
    }

    /// Open user sockets counted against one cap key: a person's subject includes the sockets of every API key they
    /// made, since a key is counted under its owner.
    pub fn user_sockets(&self, subject: &str) -> usize {
        self.users
            .lock()
            .values()
            .filter(|u| u.principal.person() == subject)
            .count()
    }

    fn broadcast_where(&self, msg: &Value, to: impl Fn(&Principal) -> bool) {
        let text = msg.to_string();
        let mut users = self.users.lock();
        // Dropping the entry drops its sender, which ends a user socket that stopped reading.
        users.retain(|_, u| !to(&u.principal) || push(&u.tx, Out::Msg(text.clone())));
    }

    /// Everyone with a role in the space.
    pub fn broadcast_space(&self, space_id: &str, msg: &Value) {
        self.broadcast_where(msg, |p| p.role_in(space_id).is_some());
    }

    /// Org admins and everyone with a role in any of `spaces` (the spaces of a screen).
    pub fn broadcast_spaces(&self, spaces: &[String], msg: &Value) {
        self.broadcast_where(msg, |p| {
            p.is_org_admin() || spaces.iter().any(|s| p.role_in(s).is_some())
        });
    }

    pub fn broadcast_all(&self, msg: &Value) {
        self.broadcast_where(msg, |_| true);
    }

    /// One user's sockets; `None` = every admin.
    pub fn send_user(&self, subject: Option<&str>, msg: &Value) {
        match subject {
            Some(sub) => self.broadcast_where(msg, |p| p.subject == sub),
            None => self.broadcast_where(msg, |p| p.is_org_admin()),
        }
    }
}
