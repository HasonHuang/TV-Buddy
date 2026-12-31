//! 临时预览会话存储。

pub mod flv;
pub mod hls;
pub mod native;
pub mod target;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// 预览会话无访问超时。
pub const SESSION_TTL: Duration = Duration::from_secs(600);
/// 同时存在的预览会话上限。
pub const MAX_SESSIONS: usize = 8;

/// 预览会话的媒体类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    Hls,
    Dash,
    Flv,
    Native,
}

/// 创建成功返回的会话摘要。
#[derive(Debug, Clone)]
pub struct SessionMeta {
    pub id: String,
    pub play_url: String,
    pub expires_at: u64,
}

/// 一个临时预览会话。
pub struct Session {
    pub id: String,
    pub kind: SessionKind,
    pub created: Instant,
    last: Mutex<Instant>,
    pub play_url: String,
    pub target: Mutex<Option<target::ResolvedTarget>>,
    pub hls: Option<hls::HlsState>,
}

impl Session {
    pub fn last_seen(&self) -> Instant {
        *self.last.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn touch(&self) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
}

/// 创建失败的分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateError {
    Limit,
}

/// 预览会话管理器。
#[derive(Default)]
pub struct Manager {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

impl Manager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create<F>(&self, kind: SessionKind, play_url: F) -> Result<SessionMeta, CreateError>
    where
        F: FnOnce(&str) -> String,
    {
        self.create_with(kind, None, None, play_url)
    }

    pub fn create_with<F>(
        &self,
        kind: SessionKind,
        target: Option<target::ResolvedTarget>,
        hls: Option<hls::HlsState>,
        play_url: F,
    ) -> Result<SessionMeta, CreateError>
    where
        F: FnOnce(&str) -> String,
    {
        self.prune(Instant::now());
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if sessions.len() >= MAX_SESSIONS {
            return Err(CreateError::Limit);
        }
        let id = loop {
            let mut bytes = [0u8; 16];
            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
            let candidate = hex::encode(bytes);
            if !sessions.contains_key(&candidate) {
                break candidate;
            }
        };
        let play_url = play_url(&id);
        let now = Instant::now();
        let session = Arc::new(Session {
            id: id.clone(),
            kind,
            created: now,
            last: Mutex::new(now),
            play_url: play_url.clone(),
            target: Mutex::new(target),
            hls,
        });
        sessions.insert(id.clone(), session);
        let expires_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().saturating_add(SESSION_TTL.as_secs()))
            .unwrap_or(0);
        Ok(SessionMeta {
            id,
            play_url,
            expires_at,
        })
    }

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        let now = Instant::now();
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = sessions.get(id).cloned()?;
        if now.saturating_duration_since(session.last_seen()) > SESSION_TTL {
            sessions.remove(id);
            return None;
        }
        session.touch();
        Some(session)
    }

    pub fn remove(&self, id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
            .is_some()
    }

    pub fn count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// 清掉超过 `SESSION_TTL` 未访问的会话。
    pub fn prune(&self, now: Instant) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, session| now.saturating_duration_since(session.last_seen()) <= SESSION_TTL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_unique_hex_ids() {
        let manager = Manager::new();
        let a = manager
            .create(SessionKind::Hls, |id| format!("/p/{id}"))
            .unwrap();
        let b = manager
            .create(SessionKind::Hls, |id| format!("/p/{id}"))
            .unwrap();
        assert_eq!(a.id.len(), 32);
        assert!(a
            .id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(a.id, b.id);
        assert!(a.play_url.contains(&a.id));
    }

    #[test]
    fn rejects_over_limit() {
        let manager = Manager::new();
        for _ in 0..MAX_SESSIONS {
            manager.create(SessionKind::Hls, |_| String::new()).unwrap();
        }
        assert_eq!(
            manager
                .create(SessionKind::Hls, |_| String::new())
                .unwrap_err(),
            CreateError::Limit
        );
        assert_eq!(manager.count(), MAX_SESSIONS);
    }

    #[test]
    fn prunes_expired_sessions() {
        let manager = Manager::new();
        let meta = manager.create(SessionKind::Hls, |_| String::new()).unwrap();
        manager.prune(Instant::now() + SESSION_TTL + Duration::from_secs(1));
        assert!(manager.get(&meta.id).is_none());
        assert_eq!(manager.count(), 0);
    }

    #[test]
    fn rejects_expired_session_on_get() {
        let manager = Manager::new();
        let meta = manager.create(SessionKind::Hls, |_| String::new()).unwrap();
        let session = manager.get(&meta.id).expect("会话存在");
        *session.last.lock().unwrap() = Instant::now() - SESSION_TTL - Duration::from_secs(1);
        assert!(manager.get(&meta.id).is_none());
        assert_eq!(manager.count(), 0);
    }

    #[test]
    fn removes_session_and_reports_missing() {
        let manager = Manager::new();
        let meta = manager.create(SessionKind::Hls, |_| String::new()).unwrap();
        assert!(manager.remove(&meta.id));
        assert!(!manager.remove(&meta.id));
        assert!(manager.get(&meta.id).is_none());
        assert_eq!(manager.count(), 0);
    }
}
