use super::*;

pub(super) struct LoginGate {
    in_flight: parking_lot::Mutex<bool>,
    cv: parking_lot::Condvar,
}

impl LoginGate {
    pub(super) fn new() -> Self {
        Self {
            in_flight: parking_lot::Mutex::new(false),
            cv: parking_lot::Condvar::new(),
        }
    }

    pub(super) fn acquire_or_wait(&self, is_fresh: impl Fn() -> bool) -> Option<LoginGuard<'_>> {
        let mut busy = self.in_flight.lock();
        loop {
            if is_fresh() {
                return None;
            }
            if !*busy {
                *busy = true;
                return Some(LoginGuard { gate: self });
            }
            self.cv.wait(&mut busy);
        }
    }
}

pub(super) struct LoginGuard<'a> {
    gate: &'a LoginGate,
}

impl Drop for LoginGuard<'_> {
    fn drop(&mut self) {
        *self.gate.in_flight.lock() = false;
        self.gate.cv.notify_all();
    }
}

pub(super) fn trimmed_api_key(config: &QbitConfig) -> Option<&str> {
    config
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
}

impl QbitDownloader {
    pub fn connect(config: QbitConfig) -> Result<Self, DownloaderError> {
        let cookie = if let Some(key) = trimmed_api_key(&config) {
            Self::verify_api_key(&config, key)?;
            tracing::info!(url = %config.url, auth = "api_key", "qBittorrent 连接成功");
            String::new()
        } else {
            let cookie = Self::login(&config)?;
            tracing::info!(url = %config.url, user = %config.username, auth = "password", "qBittorrent 连接成功");
            cookie
        };
        Ok(Self {
            config,
            cookie: parking_lot::Mutex::new(cookie),
            login_gate: LoginGate::new(),
        })
    }

    fn verify_api_key(config: &QbitConfig, api_key: &str) -> Result<(), DownloaderError> {
        let version_url = join(&config.url, "/api/v2/app/version");
        let bearer = format!("Bearer {api_key}");
        tracing::debug!(url = %version_url, "正在使用 API Key 验证 qBittorrent");
        let response = agent_for_url(&config.url, true)
            .get(&version_url)
            .header("Authorization", &bearer)
            .call()
            .map_err(|e| {
                tracing::error!(url = %config.url, error = %e, "qBittorrent API Key 验证失败");
                match e {
                    ureq::Error::StatusCode(code @ (401 | 403)) => DownloaderError::Message(format!(
                        "qBittorrent API Key 认证失败（HTTP {code}），请检查 API Key 是否有效（需 qBittorrent v5.2+）"
                    )),
                    other => http_err(other),
                }
            })?;
        let _ = read_body(response)?;
        Ok(())
    }

    fn login(config: &QbitConfig) -> Result<String, DownloaderError> {
        let body = format!(
            "username={}&password={}",
            form_enc(&config.username),
            form_enc(&config.password)
        );
        let login_url = join(&config.url, "/api/v2/auth/login");
        tracing::debug!(url = %login_url, user = %config.username, "正在连接 qBittorrent");
        let response = agent_for_url(&config.url, true)
            .post(&login_url)
            .header("Referer", &config.url)
            .header("Origin", config.url.trim_end_matches('/'))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body)
            .map_err(|e| {
                tracing::error!(url = %config.url, error = %e, "连接 qBittorrent 失败");
                http_err(e)
            })?;
        let cookie = response
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| raw.split(';').next())
            .unwrap_or("")
            .to_string();
        if cookie.is_empty() {
            tracing::error!(url = %config.url, "qBittorrent 登录未返回认证 Cookie");
            return Err(DownloaderError::Message(
                "qBittorrent login produced no cookie".into(),
            ));
        }
        Ok(cookie)
    }

    pub(super) fn cookie(&self) -> String {
        self.cookie.lock().clone()
    }

    /// Log in again unless another thread already refreshed the cookie
    /// since `stale` was used. No mutex is held across the HTTP login call.
    pub(super) fn relogin(&self, stale: &str) -> Result<(), DownloaderError> {
        let Some(_guard) = self
            .login_gate
            .acquire_or_wait(|| *self.cookie.lock() != stale)
        else {
            return Ok(());
        };
        tracing::warn!(url = %self.config.url, "qBittorrent 会话失效（403），重新登录");
        let fresh = Self::login(&self.config)?;
        *self.cookie.lock() = fresh;
        Ok(())
    }

    /// Run an authenticated request using either Bearer API key (v5.2+) or session cookie.
    /// Cookie mode re-logs in once on 403 (D-H1); API key mode never attempts cookie login.
    pub(super) fn authed<T>(
        &self,
        op: impl Fn(&str, &str) -> Result<T, ureq::Error>,
    ) -> Result<T, DownloaderError> {
        if let Some(key) = trimmed_api_key(&self.config) {
            let bearer = format!("Bearer {key}");
            return match op("Authorization", &bearer) {
                Err(ureq::Error::StatusCode(code @ (401 | 403))) => {
                    tracing::error!(url = %self.config.url, status = code, "qBittorrent API Key 认证失败");
                    Err(DownloaderError::Message(format!(
                        "qBittorrent API Key authentication failed ({code})"
                    )))
                }
                other => other.map_err(http_err),
            };
        }
        let cookie = self.cookie();
        match op("Cookie", &cookie) {
            Err(ureq::Error::StatusCode(403)) => {
                self.relogin(&cookie)?;
                match op("Cookie", &self.cookie()) {
                    Err(ureq::Error::StatusCode(403)) => {
                        tracing::error!(url = %self.config.url, "qBittorrent 重新登录后仍返回 403，认证失败");
                        Err(DownloaderError::Message(
                            "qBittorrent authentication failed (403 after re-login)".into(),
                        ))
                    }
                    other => other.map_err(http_err),
                }
            }
            other => other.map_err(http_err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn login_gate_coalesces_concurrent_waiters_and_resets_on_release() {
        let gate = Arc::new(LoginGate::new());
        let refreshed = Arc::new(AtomicBool::new(false));
        let logins = Arc::new(AtomicUsize::new(0));
        let guard = gate
            .acquire_or_wait(|| refreshed.load(Ordering::Acquire))
            .expect("first caller acquires login gate");
        logins.fetch_add(1, Ordering::SeqCst);

        let g2 = gate.clone();
        let r2 = refreshed.clone();
        let l2 = logins.clone();
        let waiter = std::thread::spawn(move || {
            if let Some(_g) = g2.acquire_or_wait(|| r2.load(Ordering::Acquire)) {
                l2.fetch_add(1, Ordering::SeqCst);
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        refreshed.store(true, Ordering::Release);
        drop(guard);
        waiter.join().unwrap();
        assert_eq!(logins.load(Ordering::SeqCst), 1);

        // After error path (cookie still stale), the next caller acquires again.
        let r3 = false;
        assert!(gate.acquire_or_wait(|| r3).is_some());
    }
}
