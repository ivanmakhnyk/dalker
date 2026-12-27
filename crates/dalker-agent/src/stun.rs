//! The STUN servers viewers and the host use to find their public addresses, so that viewers
//! outside the LAN can connect directly. Public servers unless `DALKER_STUN` says otherwise.

use tokio::sync::watch;

use crate::config_watch;

pub const KEY: &str = "DALKER_STUN";

/// The servers used when `DALKER_STUN` is not set, in order of preference. Peer connections
/// use the first two (see `dalker_webrtc::PEER_STUN_LIMIT`); the host's public IP lookup falls
/// back through all of them.
pub const DEFAULT_SERVERS: [&str; 8] = [
    "stun:stun.cloudflare.com:3478",
    "stun:stun.l.google.com:19302",
    "stun:stun.nextcloud.com:443",
    "stun:global.stun.twilio.com:3478",
    "stun:stun1.l.google.com:19302",
    "stun:stun2.l.google.com:19302",
    "stun:stun3.l.google.com:19302",
    "stun:stun4.l.google.com:19302",
];

/// What `DALKER_STUN` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stun {
    /// Not set: [`DEFAULT_SERVERS`].
    Default,
    /// `off` (or an empty value): LAN only, no third party learns any address.
    Off,
    /// The user's own STUN/TURN URLs, in place of the defaults.
    Custom(Vec<String>),
}

impl Stun {
    /// A `DALKER_STUN` value: comma-separated URLs, `off`, or empty. `None`: not set.
    pub fn from_value(value: Option<&str>) -> Self {
        match value {
            None => Self::Default,
            Some(v) => Self::from_list(v.split(',')),
        }
    }

    /// The URLs given one by one (`--stun`, repeatable) or split from one value.
    pub fn from_list<S: AsRef<str>>(urls: impl IntoIterator<Item = S>) -> Self {
        let urls: Vec<String> = urls
            .into_iter()
            .map(|u| u.as_ref().trim().to_owned())
            .filter(|u| !u.is_empty())
            .collect();
        if urls.is_empty() || urls.iter().any(|u| u.eq_ignore_ascii_case("off")) {
            Self::Off
        } else {
            Self::Custom(urls)
        }
    }

    /// The servers to use, in order. Empty: LAN only.
    pub fn servers(&self) -> Vec<String> {
        match self {
            Self::Default => DEFAULT_SERVERS.map(String::from).to_vec(),
            Self::Off => Vec::new(),
            Self::Custom(urls) => urls.clone(),
        }
    }

    /// Logs the mode and how many servers, never the URLs: a TURN URL can hold a password.
    pub fn log(&self, message: &str) {
        let server_count = self.servers().len();
        tracing::info!(mode = self.mode(), server_count, "{message}");
    }

    /// `default`, `custom` or `off`, as the settings window and diagnostics name it.
    pub fn mode(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Off => "off",
            Self::Custom(_) => "custom",
        }
    }
}

/// Gives new viewers the servers the config file asks for whenever they change.
pub async fn follow_config(
    mut config: watch::Receiver<config_watch::Snapshot>,
    started: Vec<String>,
    apply: impl Fn(Vec<String>),
) {
    let mut seen = started;
    loop {
        let now = Stun::from_value(config_watch::value(&config.borrow_and_update(), KEY));
        let servers = now.servers();
        if servers != seen {
            now.log("STUN servers changed on the host");
            apply(servers.clone());
            seen = servers;
        }
        if config.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        assert_eq!(Stun::from_value(None), Stun::Default);
        assert_eq!(
            Stun::from_value(None).servers()[0],
            "stun:stun.cloudflare.com:3478"
        );
        assert_eq!(
            Stun::from_value(None).servers()[1],
            "stun:stun.l.google.com:19302"
        );
        assert_eq!(Stun::from_value(Some("off")), Stun::Off);
        assert_eq!(Stun::from_value(Some(" OFF ")), Stun::Off);
        assert_eq!(
            Stun::from_value(Some("")),
            Stun::Off,
            "empty kept its old meaning"
        );
        assert!(Stun::Off.servers().is_empty());
        assert_eq!(
            Stun::from_value(Some("stun:a.example:3478, turn:u:p@b.example")),
            Stun::Custom(vec![
                "stun:a.example:3478".into(),
                "turn:u:p@b.example".into()
            ]),
            "the user's servers replace the defaults"
        );
        assert_eq!(Stun::from_list(["off"]), Stun::Off);
        assert_eq!(Stun::from_list(Vec::<String>::new()), Stun::Off);
    }

    /// Everything logged while `f` runs on this thread.
    async fn logged<F: std::future::Future>(f: F) -> String {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        f.await;
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        text
    }

    /// Startup and live changes log the mode and the number of servers, never a URL (the
    /// diagnostics report is checked in `diagnostics::tests`).
    #[tokio::test]
    async fn turn_credentials_stay_out_of_the_log() {
        const SECRET: &str = "PR167_FAKE_VALUE";
        let custom = Stun::from_value(Some(&format!(
            "stun:a.example:3478,turn:dummy:{SECRET}@127.0.0.1:3478"
        )));
        let text = logged(async {
            custom.log("STUN");
            let file = |text: &str| std::sync::Arc::new(crate::cli::parse_config(text));
            let (tx, rx) = watch::channel(file(""));
            let task = tokio::spawn(follow_config(rx, Stun::Default.servers(), |_| {}));
            tx.send_replace(file(&format!(
                "DALKER_STUN=turn:dummy:{SECRET}@127.0.0.1\n"
            )));
            tokio::task::yield_now().await;
            drop(tx);
            task.await.unwrap();
        })
        .await;
        assert!(text.contains("mode=\"custom\" server_count=2"), "{text}");
        assert!(
            text.contains("STUN servers changed on the host mode=\"custom\" server_count=1"),
            "{text}"
        );
        assert!(!text.contains(SECRET) && !text.contains("turn:"), "{text}");
    }

    #[tokio::test]
    async fn follows_the_file() {
        let file = |text: &str| std::sync::Arc::new(crate::cli::parse_config(text));
        let (tx, rx) = watch::channel(file(""));
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(follow_config(rx, Stun::Default.servers(), move |s| {
            seen_tx.send(s).unwrap();
        }));
        tx.send_replace(file("DALKER_STUN=off\n"));
        assert_eq!(seen_rx.recv().await.unwrap(), Vec::<String>::new());
        tx.send_replace(file("DALKER_STUN=stun:a.example\n"));
        assert_eq!(seen_rx.recv().await.unwrap(), ["stun:a.example"]);
        tx.send_replace(file("DALKER_WEB=on\n"));
        assert_eq!(seen_rx.recv().await.unwrap(), Stun::Default.servers());
        drop(tx);
        task.await.unwrap();
        assert!(seen_rx.try_recv().is_err(), "nothing changed twice");
    }
}
