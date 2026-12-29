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

/// Per-socket queue size; clients that stop reading are dropped.
const QUEUE: usize = 1024;

type Tx = mpsc::Sender<Out>;

/// Sends a message to a socket queue.
/// Returns false when the socket is gone or too far behind.
fn push(tx: &Tx, msg: Out) -> bool {
    tx.try_send(msg).is_ok()
}

struct Device {
    conn: u64,
    tx: Tx,
    /// Screens watched via control/confidence, not played.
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
    /// Connections dropped for falling behind; socket tasks still must unregister.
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
        // Overflowed connections need no removal; node is offline only if not reconnected.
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

    /// Remove gone/behind node; dropping sender ends socket.
    fn drop_node(&self, devices: &mut HashMap<String, Device>, node_id: &str) {
        if let Some(d) = devices.remove(node_id) {
            tracing::warn!(node_id, "dropping a node socket that stopped reading");
            self.overflowed.lock().insert(d.conn);
        }
    }

    /// Replace watched screens; return previous set or `None` if offline.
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

    /// Send `msg` to online watchers of `screen_id`, except `except`.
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

    /// Register if under `max`; atomic; API keys count towards maker.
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

    /// Close all sockets for `subject`; full queues are dropped.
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

    /// Close the sockets of API keys `owner` made.
    pub fn close_keys_of(&self, owner: &str) {
        self.close_where(|p| p.is_key() && p.person() == owner);
    }

    /// Close every signed-in person's and API key's socket, so each reconnects with the roles
    /// held now.
    pub fn close_members(&self) {
        self.close_where(|p| !p.is_guest());
    }

    fn close_where(&self, which: impl Fn(&Principal) -> bool) {
        self.users.lock().retain(|_, u| {
            let close = which(&u.principal);
            if close {
                let _ = push(&u.tx, Out::Close);
            }
            !close
        });
    }

    /// Sockets counted against `subject`; API keys count towards maker.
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
        // Guest links never get broadcasts; `send_guests` is their only way in.
        users.retain(|_, u| {
            u.principal.is_guest() || !to(&u.principal) || push(&u.tx, Out::Msg(text.clone()))
        });
    }

    /// Guest sockets whose link is for `screen_id`.
    pub fn send_guests(&self, screen_id: &str, msg: &Value) {
        let text = msg.to_string();
        self.users.lock().retain(|_, u| {
            u.principal.guest_screen_id.as_deref() != Some(screen_id)
                || push(&u.tx, Out::Msg(text.clone()))
        });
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
            None => self.broadcast_where(msg, Principal::is_org_admin),
        }
    }
}
