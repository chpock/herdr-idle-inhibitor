use super::{APP_ID, KdeRow, Kind, PowerEvent, REASON};
use crate::diagnostics::Logger;
use std::{os::fd::AsRawFd, time::Duration};
use tokio::sync::mpsc::Sender;
use zbus::zvariant::OwnedFd;
use zbus::{Connection, Proxy};

fn spec(kind: &Kind) -> (&'static str, &'static str, &'static str) {
    match kind {
        Kind::Hypridle => (LOGIN1_SERVICE, LOGIN1_PATH, LOGIN1_MANAGER),
        Kind::Gnome => (
            "org.gnome.SessionManager",
            "/org/gnome/SessionManager",
            "org.gnome.SessionManager",
        ),
        Kind::Kde => (
            "org.kde.Solid.PowerManagement",
            "/org/kde/Solid/PowerManagement/PolicyAgent",
            "org.kde.Solid.PowerManagement.PolicyAgent",
        ),
        _ => unreachable!(),
    }
}
async fn owner(conn: &Connection, service: &str) -> anyhow::Result<String> {
    let p = zbus::fdo::DBusProxy::new(conn).await?;
    Ok(p.get_name_owner(service.try_into()?).await?.to_string())
}

pub(super) async fn qualify(kind: &Kind) -> anyhow::Result<()> {
    let (bin, args, version) = match kind {
        Kind::Hypridle => ("hypridle", vec!["--version"], "0.1.8"),
        Kind::Gnome => ("gnome-session", vec!["--version"], "51.0"),
        Kind::Kde => {
            let bin = [
                "/usr/lib/org_kde_powerdevil",
                "/usr/libexec/org_kde_powerdevil",
            ]
            .into_iter()
            .find(|p| std::path::Path::new(p).is_file())
            .unwrap_or("org_kde_powerdevil");
            (bin, vec!["--version"], "6.7.5")
        }
        _ => unreachable!(),
    };
    let out = crate::herdr::discovery::bounded_command(
        std::path::Path::new(bin),
        &args,
        &Default::default(),
    )
    .await?;
    anyhow::ensure!(
        String::from_utf8(out)?
            .split_whitespace()
            .any(|v| v.trim_start_matches('v') == version),
        "unqualified desktop version"
    );
    Ok(())
}
fn kde_reason(tag: Option<String>) -> String {
    match tag {
        Some(tag) => format!("{REASON} ({tag})"),
        None => REASON.to_owned(),
    }
}

pub struct Resource {
    conn: Option<Connection>,
    kind: Kind,
    service_owner: String,
    cookie: Option<u32>,
    fd: Option<OwnedFd>,
    reason: String,
    kde_confirmed: bool,
}
impl Resource {
    pub async fn acquire(kind: &Kind) -> anyhow::Result<Self> {
        let conn = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            if *kind == Kind::Hypridle {
                Connection::system().await
            } else {
                Connection::session().await
            }
        })
        .await??;
        Self::acquire_on(kind, conn).await
    }
    async fn acquire_on(kind: &Kind, conn: Connection) -> anyhow::Result<Self> {
        // PowerDevil lists requests by application and reason, without the
        // cookie. Keep this pair stable for saved blocks but distinct across
        // Herdr configurations sharing the same desktop.
        let reason = if *kind == Kind::Kde {
            kde_reason(crate::runtime::paths::kde_config_tag()?)
        } else {
            REASON.to_owned()
        };
        Self::acquire_with_reason(kind, conn, reason).await
    }
    async fn acquire_with_reason(
        kind: &Kind,
        conn: Connection,
        reason: String,
    ) -> anyhow::Result<Self> {
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let (service, path, iface) = spec(kind);
            let service_owner = owner(&conn, service).await?;
            let proxy = Proxy::new(&conn, service_owner.as_str(), path, iface).await?;
            let (cookie, fd) = match kind {
                Kind::Hypridle => {
                    let fd: OwnedFd = proxy
                        .call("Inhibit", &("idle", APP_ID, reason.as_str(), "block"))
                        .await?;
                    // SAFETY: descriptor is live and uniquely owned; CLOEXEC prevents child inheritance.
                    unsafe {
                        anyhow::ensure!(
                            libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) != -1,
                            "cannot protect inhibitor descriptor"
                        );
                    }
                    (None, Some(fd))
                }
                Kind::Gnome => (
                    Some(
                        proxy
                            .call("Inhibit", &(APP_ID, 0u32, reason.as_str(), 4u32))
                            .await?,
                    ),
                    None,
                ),
                Kind::Kde => {
                    let _: Vec<KdeRow> = proxy.get_property("RequestedInhibitions").await?;
                    let _: Vec<KdeRow> = proxy.get_property("ActiveInhibitions").await?;
                    (
                        Some(
                            proxy
                                .call("AddInhibition", &(1u32, APP_ID, reason.as_str()))
                                .await?,
                        ),
                        None,
                    )
                }
                _ => unreachable!(),
            };
            Ok::<_, anyhow::Error>((service_owner, cookie, fd))
        })
        .await;
        match result {
            Ok(Ok((service_owner, cookie, fd))) => Ok(Self {
                conn: Some(conn),
                kind: kind.clone(),
                service_owner,
                cookie,
                fd,
                reason,
                kde_confirmed: false,
            }),
            other => {
                let _ = conn.close().await;
                match other {
                    Ok(Err(e)) => Err(e),
                    Err(e) => Err(e.into()),
                    _ => unreachable!(),
                }
            }
        }
    }
    pub async fn state(&mut self) -> anyhow::Result<String> {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let Some(conn) = self.conn.as_ref() else {
                return Ok("none".into());
            };
            let (service, path, iface) = spec(&self.kind);
            anyhow::ensure!(
                owner(conn, service).await? == self.service_owner,
                "native service restarted"
            );
            if self.kind == Kind::Kde {
                let p = Proxy::new(conn, self.service_owner.as_str(), path, iface).await?;
                let requested: Vec<KdeRow> = p.get_property("RequestedInhibitions").await?;
                let active: Vec<KdeRow> = p.get_property("ActiveInhibitions").await?;
                Ok(super::kde_state_for_reason(
                    &requested,
                    &active,
                    &self.reason,
                    &mut self.kde_confirmed,
                )?
                .into())
            } else {
                Ok("accepted".into())
            }
        })
        .await?
    }
    pub async fn release(&mut self) -> anyhow::Result<()> {
        self.fd.take();
        let Some(conn) = self.conn.take() else {
            return Ok(());
        };
        let result = if let Some(cookie) = self.cookie.take() {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let (_, path, iface) = spec(&self.kind);
                let p = Proxy::new(&conn, self.service_owner.as_str(), path, iface).await?;
                let method = if self.kind == Kind::Gnome {
                    "Uninhibit"
                } else {
                    "ReleaseInhibition"
                };
                p.call::<_, _, ()>(method, &cookie).await?;
                Ok::<_, anyhow::Error>(())
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r)
        } else {
            Ok(())
        };
        // Even failed/timed-out cookie release closes the sole owning connection.
        conn.close().await?;
        result
    }
}
impl Drop for Resource {
    fn drop(&mut self) {
        self.fd.take();
        if let Some(conn) = self.conn.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let _ = conn.close().await;
            });
        }
    }
}

const LOGIN1_SERVICE: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_MANAGER: &str = "org.freedesktop.login1.Manager";

pub fn watch_power(tx: Sender<PowerEvent>, logger: Option<Logger>) {
    tokio::spawn(watch_power_on(tx, None, logger));
}

struct PowerSubscription {
    messages: zbus::MessageStream,
    owner_lookup: zbus::message::Sequence,
    owners: zbus::MatchRule<'static>,
    signals: zbus::MatchRule<'static>,
}

impl PowerSubscription {
    async fn next(&mut self) -> Option<bool> {
        use futures_util::StreamExt;
        while let Some(Ok(message)) = self.messages.next().await {
            // A queued change can be the appointment of the very owner we
            // just resolved. Only changes after the lookup retire that owner.
            if message.recv_position() <= self.owner_lookup {
                continue;
            }
            // Also filter locally: directed messages can bypass bus match
            // rules, and a well-known sender is not checked by matches().
            if message
                .header()
                .sender()
                .is_some_and(|s| s.as_str() == "org.freedesktop.DBus")
                && self.owners.matches(&message).ok()?
            {
                break;
            }
            if self.signals.matches(&message).ok()? {
                return message.body().deserialize().ok();
            }
        }
        None
    }
}
async fn sleep_snapshot(conn: &Connection, service_owner: &str) -> anyhow::Result<bool> {
    // logind does not send PropertiesChanged for PreparingForSleep.
    let properties = Proxy::new(
        conn,
        service_owner,
        LOGIN1_PATH,
        "org.freedesktop.DBus.Properties",
    )
    .await?;
    let value: zbus::zvariant::OwnedValue = properties
        .call("Get", &(LOGIN1_MANAGER, "PreparingForSleep"))
        .await?;
    anyhow::ensure!(
        owner(conn, LOGIN1_SERVICE).await? == service_owner,
        "logind changed"
    );
    Ok(bool::try_from(value)?)
}

async fn subscribe_power(
    address: Option<&str>,
    was_sleeping: bool,
) -> anyhow::Result<(PowerSubscription, Option<bool>)> {
    let conn = match address {
        Some(address) => zbus::connection::Builder::address(address)?.build().await?,
        None => Connection::system().await?,
    };
    // One connection and one receive queue preserve the order of a final
    // sleep signal and a change of owner. Drop this dedicated connection
    // (and both rules) at the change; never follow the retired sender.
    let messages = zbus::MessageStream::from(&conn);
    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    let owners = watch_logind_owner(&dbus).await?;
    subscribe_to_logind(&dbus, messages, owners, was_sleeping).await
}

async fn watch_logind_owner(
    dbus: &zbus::fdo::DBusProxy<'_>,
) -> anyhow::Result<zbus::MatchRule<'static>> {
    let owners = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")?
        .path("/org/freedesktop/DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .arg(0, LOGIN1_SERVICE)?
        .build();
    dbus.add_match_rule(owners.clone()).await?;
    Ok(owners)
}

async fn subscribe_to_logind(
    dbus: &zbus::fdo::DBusProxy<'_>,
    messages: zbus::MessageStream,
    owners: zbus::MatchRule<'static>,
    was_sleeping: bool,
) -> anyhow::Result<(PowerSubscription, Option<bool>)> {
    let conn = dbus.inner().connection();
    let reply = dbus
        .inner()
        .call_method("GetNameOwner", &LOGIN1_SERVICE)
        .await?;
    let service_owner: String = reply.body().deserialize()?;
    let signals = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(service_owner.clone())?
        .path(LOGIN1_PATH)?
        .interface(LOGIN1_MANAGER)?
        .member("PrepareForSleep")?
        .build();
    dbus.add_match_rule(signals.clone()).await?;

    let mut subscription = PowerSubscription {
        messages,
        owner_lookup: reply.recv_position(),
        owners,
        signals,
    };
    // Once subscribed, the first explicit transition takes precedence over
    // the snapshot. Don't wait for a stalled Get or discard a final signal
    // because its sender vanished before replying. Keep the same queue for
    // subsequent transitions and stop at the first change of owner.
    let initial = tokio::select! {
        biased;
        signal = subscription.next() => Some(signal.ok_or_else(|| anyhow::anyhow!("logind disconnected"))?),
        snapshot = sleep_snapshot(conn, &service_owner) => {
            let sleeping = snapshot?;
            // An awake snapshot can reconcile a missed wake, but unlike an
            // explicit resume, it does not by itself establish a transition.
            (sleeping || was_sleeping).then_some(sleeping)
        }
    };
    Ok((subscription, initial))
}

async fn send_power_event(
    tx: &Sender<PowerEvent>,
    previous: &mut Option<bool>,
    sleeping: bool,
) -> bool {
    // A gap can independently wake the controller. Only it knows whether
    // a new Suspend is redundant, even if the last signal was also true.
    if !sleeping && *previous == Some(false) {
        return true;
    }
    *previous = Some(sleeping);
    let event = if sleeping {
        PowerEvent::Suspend
    } else {
        PowerEvent::Resume
    };
    tx.send(event).await.is_ok()
}

async fn watch_power_on(
    tx: Sender<PowerEvent>,
    address: Option<String>,
    mut logger: Option<Logger>,
) {
    let mut report = |message: &str| {
        if let Some(log) = &mut logger {
            log.transition(message);
        } else {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "{message}");
        }
    };
    const INITIAL: Duration = Duration::from_millis(100);
    let mut delay = INITIAL;
    let mut previous = None;
    loop {
        let setup = tokio::select! {
            _ = tx.closed() => return,
            result = tokio::time::timeout(Duration::from_secs(2), subscribe_power(address.as_deref(), previous == Some(true))) => result,
        };
        if let Ok(Ok((mut subscription, initial))) = setup {
            if delay != INITIAL {
                report("Linux power-event subscription restored");
            }
            delay = INITIAL;
            previous = None;
            if let Some(sleeping) = initial
                && !send_power_event(&tx, &mut previous, sleeping).await
            {
                return;
            }
            loop {
                let sleeping = tokio::select! {
                    _ = tx.closed() => return,
                    event = subscription.next() => match event {
                        Some(value) => value,
                        None => break,
                    },
                };
                if !send_power_event(&tx, &mut previous, sleeping).await {
                    return;
                }
            }
        }
        if delay == INITIAL {
            report("Linux power-event source unavailable; retrying");
        }
        tokio::select! {
            _ = tx.closed() => return,
            _ = tokio::time::sleep(delay) => (),
        }
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::BufRead,
        process::{Child, Command, Stdio},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };
    struct Bus {
        child: Child,
        address: String,
    }
    impl Bus {
        fn start() -> Self {
            let mut child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon required for isolated protocol tests");
            let mut address = String::new();
            std::io::BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            Self {
                child,
                address: address.trim().into(),
            }
        }
        async fn connect(&self) -> Connection {
            zbus::connection::Builder::address(self.address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap()
        }
    }
    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    async fn assert_disconnected(observer: &Connection, name: &str) {
        // Closing a socket does not wait for the bus to retire its unique
        // name. A query on a different connection can overtake that cleanup.
        tokio::time::timeout(Duration::from_secs(2), async {
            use futures_util::StreamExt;
            let bus = zbus::fdo::DBusProxy::new(observer).await.unwrap();
            // Subscribe before checking: the name may already be gone, or it
            // may disappear while NameHasOwner is in flight.
            let mut lost = bus
                .receive_name_owner_changed_with_args(&[(0, name), (2, "")])
                .await
                .unwrap();
            if bus.name_has_owner(name.try_into().unwrap()).await.unwrap() {
                lost.next()
                    .await
                    .expect("bus closed before NameOwnerChanged");
                assert!(!bus.name_has_owner(name.try_into().unwrap()).await.unwrap());
            }
        })
        .await
        .expect("D-Bus did not confirm disconnection of the inhibitor client");
    }

    struct PowerManager {
        sleeping: Arc<AtomicBool>,
        read_started: Option<Arc<tokio::sync::Notify>>,
        allow_read: Option<Arc<tokio::sync::Notify>>,
    }
    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl PowerManager {
        #[zbus(property)]
        async fn preparing_for_sleep(&self) -> bool {
            if let Some(read_started) = &self.read_started {
                read_started.notify_one();
                self.allow_read.as_ref().unwrap().notified().await;
            }
            self.sleeping.load(Ordering::SeqCst)
        }
    }
    async fn install_logind(conn: &Connection, manager: PowerManager) {
        conn.object_server()
            .at("/org/freedesktop/login1", manager)
            .await
            .unwrap();
        conn.request_name("org.freedesktop.login1").await.unwrap();
    }
    async fn send_prepare_for_sleep(conn: &Connection, sleeping: &Arc<AtomicBool>, value: bool) {
        sleeping.store(value, Ordering::SeqCst);
        conn.emit_signal(
            None::<&str>,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            &value,
        )
        .await
        .unwrap();
    }
    async fn receive_power_event(
        rx: &mut tokio::sync::mpsc::Receiver<super::super::PowerEvent>,
    ) -> super::super::PowerEvent {
        match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await {
            Ok(Some(event)) => event,
            Ok(None) => panic!("power event channel closed"),
            Err(_) => panic!("timed out waiting for power event"),
        }
    }
    async fn assert_no_power_event(
        rx: &mut tokio::sync::mpsc::Receiver<super::super::PowerEvent>,
        duration: std::time::Duration,
    ) {
        match tokio::time::timeout(duration, rx.recv()).await {
            Err(_) => {}
            Ok(Some(_)) => panic!("unexpected power event"),
            Ok(None) => panic!("power event channel closed"),
        }
    }

    #[tokio::test]
    async fn power_watch_accepts_the_owner_appointed_before_lookup() {
        let bus = Bus::start();
        let conn = bus.connect().await;
        let messages = zbus::MessageStream::from(&conn);
        let dbus = zbus::fdo::DBusProxy::new(&conn).await.unwrap();
        let owners = watch_logind_owner(&dbus).await.unwrap();
        // Queue the appointment before GetNameOwner, then retire this same
        // sender after setup. Only the latter change ends the subscription.
        let service = bus.connect().await;
        let sleeping = Arc::new(AtomicBool::new(true));
        install_logind(
            &service,
            PowerManager {
                sleeping: sleeping.clone(),
                read_started: None,
                allow_read: None,
            },
        )
        .await;
        let (mut subscription, initial) = tokio::time::timeout(
            Duration::from_secs(2),
            subscribe_to_logind(&dbus, messages, owners, false),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(initial, Some(true));
        send_prepare_for_sleep(&service, &sleeping, false).await;
        service.release_name(LOGIN1_SERVICE).await.unwrap();
        send_prepare_for_sleep(&service, &sleeping, true).await;
        for expected in [Some(false), None] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), subscription.next())
                    .await
                    .unwrap(),
                expected
            );
        }
    }

    const OUTAGE: &str = "Linux power-event source unavailable; retrying";

    async fn wait_for_outage(
        path: &std::path::Path,
        rx: &mut tokio::sync::mpsc::Receiver<PowerEvent>,
    ) {
        // The log is written only after a failed setup or a lost subscription.
        // A running task alone doesn't tell us whether it has tried to connect.
        tokio::time::timeout(Duration::from_secs(2), async {
            while !std::fs::read_to_string(path).unwrap().contains(OUTAGE) {
                // A missing service cannot report either suspend or resume.
                assert_no_power_event(rx, Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("outage missing from the active monitor log");
    }

    #[tokio::test]
    async fn power_watch_reports_loss_and_recovery_to_the_current_log_after_rotation() {
        let dir = crate::fixtures::tempdir();
        let state = dir.path().join("state");
        let path = state.join("monitor.log");
        let mut logger = Logger::new(&state).unwrap();
        let bus = Bus::start();
        let service = bus.connect().await;
        install_logind(
            &service,
            PowerManager {
                sleeping: Arc::new(AtomicBool::new(true)),
                read_started: None,
                allow_read: None,
            },
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(watch_power_on(
            tx,
            Some(bus.address.clone()),
            Some(logger.clone()),
        ));
        assert!(matches!(
            receive_power_event(&mut rx).await,
            PowerEvent::Suspend
        ));

        // The first rotation leaves the original file reachable as .1.
        // Only the second rotation removes its last directory entry.
        for marker in ["request_withdrawn", "request_desired"] {
            std::fs::File::options()
                .append(true)
                .open(&path)
                .unwrap()
                .set_len(1024 * 1024)
                .unwrap();
            logger.transition(marker);
            assert!(std::fs::read_to_string(&path).unwrap().contains(marker));
        }
        service.release_name(LOGIN1_SERVICE).await.unwrap();
        wait_for_outage(&path, &mut rx).await;
        service.request_name(LOGIN1_SERVICE).await.unwrap();
        assert!(matches!(
            receive_power_event(&mut rx).await,
            PowerEvent::Suspend
        ));
        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        let log = std::fs::read_to_string(path).unwrap();
        let restored = "Linux power-event subscription restored";
        assert_eq!(log.matches(OUTAGE).count(), 1);
        assert_eq!(log.matches(restored).count(), 1);
        assert!(log.find(OUTAGE).unwrap() < log.find(restored).unwrap());
    }

    #[tokio::test]
    async fn power_watch_recovers_setup_and_reconciles_login1_owner_changes() {
        let bus = Bus::start();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let dir = crate::fixtures::tempdir();
        let state = dir.path().join("state");
        let logger = Logger::new(&state).unwrap();
        let task = tokio::spawn(watch_power_on(tx, Some(bus.address.clone()), Some(logger)));
        wait_for_outage(&state.join("monitor.log"), &mut rx).await;
        assert!(
            !task.is_finished(),
            "watcher should survive a setup failure"
        );

        let first = bus.connect().await;
        install_logind(
            &first,
            PowerManager {
                sleeping: Arc::new(AtomicBool::new(true)),
                read_started: None,
                allow_read: None,
            },
        )
        .await;
        assert!(matches!(
            receive_power_event(&mut rx).await,
            super::super::PowerEvent::Suspend
        ));

        first.release_name("org.freedesktop.login1").await.unwrap();
        assert_no_power_event(&mut rx, std::time::Duration::from_millis(100)).await;

        let second = bus.connect().await;
        install_logind(
            &second,
            PowerManager {
                sleeping: Arc::new(AtomicBool::new(true)),
                read_started: None,
                allow_read: None,
            },
        )
        .await;
        // The controller may have resumed independently after an execution
        // gap. It needs the new owner's sleep state even when it matches the
        // last event received over this separate connection.
        assert!(matches!(
            receive_power_event(&mut rx).await,
            PowerEvent::Suspend
        ));

        second.release_name("org.freedesktop.login1").await.unwrap();
        let third = bus.connect().await;
        install_logind(
            &third,
            PowerManager {
                sleeping: Arc::new(AtomicBool::new(false)),
                read_started: None,
                allow_read: None,
            },
        )
        .await;
        assert!(matches!(
            receive_power_event(&mut rx).await,
            super::super::PowerEvent::Resume
        ));
        assert_no_power_event(&mut rx, std::time::Duration::from_millis(100)).await;

        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("watcher should stop when the receiver closes")
            .unwrap();
    }

    #[tokio::test]
    async fn power_watch_preserves_sleep_before_service_loss_and_ignores_retired_sender() {
        let bus = Bus::start();
        let service = bus.connect().await;
        let sleeping = Arc::new(AtomicBool::new(true));
        install_logind(
            &service,
            PowerManager {
                sleeping: sleeping.clone(),
                read_started: None,
                allow_read: None,
            },
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let watcher = watch_power_on(tx, Some(bus.address.clone()), None);
        tokio::pin!(watcher);
        let next = async |watcher: &mut std::pin::Pin<&mut _>, rx: &mut _| {
            tokio::select! {
                _ = watcher => panic!("watcher exited"),
                event = receive_power_event(rx) => event,
            }
        };
        assert!(matches!(
            next(&mut watcher, &mut rx).await,
            PowerEvent::Suspend
        ));
        send_prepare_for_sleep(&service, &sleeping, false).await;
        assert!(matches!(
            next(&mut watcher, &mut rx).await,
            PowerEvent::Resume
        ));

        // Park the consumer, not the bus. Both inputs are now ready when we
        // resume polling. Only the signal before the loss belongs to logind.
        send_prepare_for_sleep(&service, &sleeping, true).await;
        service.release_name(LOGIN1_SERVICE).await.unwrap();
        send_prepare_for_sleep(&service, &sleeping, false).await;
        let replacement = bus.connect().await;
        let current = Arc::new(AtomicBool::new(true));
        install_logind(
            &replacement,
            PowerManager {
                sleeping: current.clone(),
                read_started: None,
                allow_read: None,
            },
        )
        .await;
        assert!(matches!(
            next(&mut watcher, &mut rx).await,
            PowerEvent::Suspend
        ));
        assert!(matches!(
            next(&mut watcher, &mut rx).await,
            PowerEvent::Suspend
        ));
        send_prepare_for_sleep(&replacement, &current, false).await;
        assert!(matches!(
            next(&mut watcher, &mut rx).await,
            PowerEvent::Resume
        ));
    }

    #[tokio::test]
    async fn power_watch_preserves_resume_signals_received_during_initial_read() {
        let bus = Bus::start();
        let service = bus.connect().await;
        let sleeping = Arc::new(AtomicBool::new(false));
        let read_started = Arc::new(tokio::sync::Notify::new());
        let allow_read = Arc::new(tokio::sync::Notify::new());
        install_logind(
            &service,
            PowerManager {
                sleeping: sleeping.clone(),
                read_started: Some(read_started.clone()),
                allow_read: Some(allow_read.clone()),
            },
        )
        .await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(watch_power_on(tx, Some(bus.address.clone()), None));
        tokio::time::timeout(std::time::Duration::from_secs(2), read_started.notified())
            .await
            .expect("watcher should read the state after subscribing");
        send_prepare_for_sleep(&service, &sleeping, false).await;
        send_prepare_for_sleep(&service, &sleeping, false).await;
        allow_read.notify_one();

        assert!(matches!(
            receive_power_event(&mut rx).await,
            super::super::PowerEvent::Resume
        ));
        assert_no_power_event(&mut rx, std::time::Duration::from_millis(100)).await;
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("watcher should stop when the receiver closes")
            .unwrap();
    }

    #[tokio::test]
    async fn power_watch_preserves_suspend_before_owner_loss_during_initial_read() {
        let bus = Bus::start();
        let service = bus.connect().await;
        let sleeping = Arc::new(AtomicBool::new(false));
        let read_started = Arc::new(tokio::sync::Notify::new());
        let allow_read = Arc::new(tokio::sync::Notify::new());
        install_logind(
            &service,
            PowerManager {
                sleeping: sleeping.clone(),
                read_started: Some(read_started.clone()),
                allow_read: Some(allow_read.clone()),
            },
        )
        .await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(watch_power_on(tx, Some(bus.address.clone()), None));
        tokio::time::timeout(std::time::Duration::from_secs(2), read_started.notified())
            .await
            .expect("watcher should read the state after subscribing");

        send_prepare_for_sleep(&service, &sleeping, true).await;
        service.release_name(LOGIN1_SERVICE).await.unwrap();
        let replacement = bus.connect().await;
        let awake = Arc::new(AtomicBool::new(false));
        install_logind(
            &replacement,
            PowerManager {
                sleeping: awake,
                read_started: None,
                allow_read: None,
            },
        )
        .await;
        assert_eq!(
            owner(&service, LOGIN1_SERVICE).await.unwrap(),
            replacement.unique_name().unwrap().as_str()
        );
        allow_read.notify_one();

        assert!(matches!(
            receive_power_event(&mut rx).await,
            PowerEvent::Suspend
        ));
        assert!(matches!(
            receive_power_event(&mut rx).await,
            PowerEvent::Resume
        ));
        assert_no_power_event(&mut rx, std::time::Duration::from_millis(100)).await;

        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("watcher should stop when the receiver closes")
            .unwrap();
    }

    async fn interrupted_sleep_read(disconnect: bool) {
        let bus = Bus::start();
        let service = bus.connect().await;
        let sleeping = Arc::new(AtomicBool::new(false));
        let read_started = Arc::new(tokio::sync::Notify::new());
        let allow_read = Arc::new(tokio::sync::Notify::new());
        install_logind(
            &service,
            PowerManager {
                sleeping: sleeping.clone(),
                read_started: Some(read_started.clone()),
                allow_read: Some(allow_read.clone()),
            },
        )
        .await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(watch_power_on(tx, Some(bus.address.clone()), None));
        tokio::time::timeout(std::time::Duration::from_secs(2), read_started.notified())
            .await
            .expect("watcher should read the state after subscribing");

        send_prepare_for_sleep(&service, &sleeping, true).await;
        // Keep the Get handler blocked. Losing the peer must not discard the
        // signal, nor may a slow read delay withdrawal until the setup timeout.
        if disconnect {
            service.clone().close().await.unwrap();
        }
        assert!(matches!(
            receive_power_event(&mut rx).await,
            PowerEvent::Suspend
        ));
        if !disconnect {
            service.release_name(LOGIN1_SERVICE).await.unwrap();
            allow_read.notify_one();
        }

        let replacement = bus.connect().await;
        install_logind(
            &replacement,
            PowerManager {
                sleeping: Arc::new(AtomicBool::new(false)),
                read_started: None,
                allow_read: None,
            },
        )
        .await;
        assert!(matches!(
            receive_power_event(&mut rx).await,
            PowerEvent::Resume
        ));
        assert_no_power_event(&mut rx, std::time::Duration::from_millis(100)).await;

        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("watcher should stop when the receiver closes")
            .unwrap();
    }

    #[tokio::test]
    async fn power_watch_preserves_suspend_when_owner_disconnects_during_read() {
        interrupted_sleep_read(true).await;
    }

    #[tokio::test]
    async fn power_watch_withdraws_even_when_initial_read_stalls() {
        interrupted_sleep_read(false).await;
    }

    #[tokio::test]
    async fn power_event_sender_preserves_events_under_channel_pressure() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.send(super::super::PowerEvent::Suspend).await.unwrap();
        let pending_tx = tx.clone();
        let mut pending =
            tokio::spawn(
                async move { send_power_event(&pending_tx, &mut Some(true), false).await },
            );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut pending)
                .await
                .is_err(),
            "send should remain pending while the channel is full"
        );

        assert!(matches!(
            receive_power_event(&mut rx).await,
            super::super::PowerEvent::Suspend
        ));
        assert!(matches!(
            receive_power_event(&mut rx).await,
            super::super::PowerEvent::Resume
        ));
        assert!(pending.await.unwrap());
    }
    type LogindCalls = Arc<Mutex<Vec<(String, String, String, String)>>>;
    type GnomeCalls = Arc<Mutex<Vec<(String, u32, String, u32)>>>;
    struct Logind {
        calls: LogindCalls,
        peer: Arc<Mutex<Option<std::os::unix::net::UnixStream>>>,
    }
    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Logind {
        fn inhibit(&self, what: &str, who: &str, why: &str, mode: &str) -> OwnedFd {
            self.calls
                .lock()
                .unwrap()
                .push((what.into(), who.into(), why.into(), mode.into()));
            let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
            b.set_nonblocking(true).unwrap();
            *self.peer.lock().unwrap() = Some(b);
            let fd: std::os::fd::OwnedFd = a.into();
            OwnedFd::from(fd)
        }
    }
    struct Gnome {
        calls: GnomeCalls,
        released: Arc<Mutex<Vec<u32>>>,
        withhold_reply: bool,
        release_fail: Arc<AtomicBool>,
    }
    #[zbus::interface(name = "org.gnome.SessionManager")]
    impl Gnome {
        async fn inhibit(&self, app: &str, xid: u32, reason: &str, flags: u32) -> u32 {
            self.calls
                .lock()
                .unwrap()
                .push((app.into(), xid, reason.into(), flags));
            if self.withhold_reply {
                std::future::pending::<()>().await;
            }
            7
        }
        fn uninhibit(&self, cookie: u32) -> zbus::fdo::Result<()> {
            self.released.lock().unwrap().push(cookie);
            if self.release_fail.load(Ordering::SeqCst) {
                Err(zbus::fdo::Error::Failed("injected failure".into()))
            } else {
                Ok(())
            }
        }
    }
    struct Kde {
        calls: Arc<Mutex<Vec<u32>>>,
        flags: Arc<std::sync::atomic::AtomicU32>,
        reason: Arc<Mutex<Option<String>>>,
    }
    #[zbus::interface(name = "org.kde.Solid.PowerManagement.PolicyAgent")]
    impl Kde {
        fn add_inhibition(&self, types: u32, app: &str, reason: &str) -> u32 {
            assert_eq!(app, APP_ID);
            assert!(reason.starts_with(REASON));
            *self.reason.lock().unwrap() = Some(reason.into());
            self.calls.lock().unwrap().push(types);
            9
        }
        fn release_inhibition(&self, cookie: u32) {
            assert_eq!(cookie, 9);
            self.calls.lock().unwrap().push(0);
        }
        #[zbus(property)]
        fn requested_inhibitions(&self) -> Vec<KdeRow> {
            if self.flags.load(Ordering::SeqCst) == u32::MAX {
                return vec![];
            }
            let reason = self
                .reason
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| REASON.into());
            vec![(
                "sleep".into(),
                APP_ID.into(),
                reason,
                "block".into(),
                self.flags.load(Ordering::SeqCst),
            )]
        }
        #[zbus(property)]
        fn active_inhibitions(&self) -> Vec<KdeRow> {
            if self.flags.load(Ordering::SeqCst) == 3 {
                self.requested_inhibitions()
            } else {
                vec![]
            }
        }
    }
    struct KdeRequests {
        requests: Arc<Mutex<Vec<(u32, KdeRow)>>>,
    }
    #[zbus::interface(name = "org.kde.Solid.PowerManagement.PolicyAgent")]
    impl KdeRequests {
        fn add_inhibition(&self, types: u32, app: &str, reason: &str) -> u32 {
            assert_eq!(types, 1);
            assert_eq!(app, APP_ID);
            let mut requests = self.requests.lock().unwrap();
            let cookie = requests.len() as u32 + 1;
            requests.push((
                cookie,
                ("sleep".into(), app.into(), reason.into(), "block".into(), 3),
            ));
            cookie
        }
        fn release_inhibition(&self, cookie: u32) {
            self.requests
                .lock()
                .unwrap()
                .retain(|(id, _)| *id != cookie);
        }
        #[zbus(property)]
        fn requested_inhibitions(&self) -> Vec<KdeRow> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|(_, row)| row.clone())
                .collect()
        }
        #[zbus(property)]
        fn active_inhibitions(&self) -> Vec<KdeRow> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, row)| row.4 & 1 != 0)
                .map(|(_, row)| row.clone())
                .collect()
        }
    }
    #[test]
    fn kde_only_labels_nonstandard_configurations() {
        assert_eq!(kde_reason(None), REASON);
        assert_eq!(
            kde_reason(Some("a91c42e70b35".into())),
            format!("{REASON} (a91c42e70b35)")
        );
    }
    #[tokio::test]
    async fn kde_resources_do_not_claim_sibling_request_state() {
        let bus = Bus::start();
        let service = bus.connect().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        service
            .object_server()
            .at(
                "/org/kde/Solid/PowerManagement/PolicyAgent",
                KdeRequests {
                    requests: requests.clone(),
                },
            )
            .await
            .unwrap();
        service
            .request_name("org.kde.Solid.PowerManagement")
            .await
            .unwrap();
        // PowerDevil remembers the application and reason across requests.
        let mut previous = Resource::acquire_on(&Kind::Kde, bus.connect().await)
            .await
            .unwrap();
        let saved_reason = requests.lock().unwrap()[0].1.2.clone();
        previous.release().await.unwrap();
        let mut first = Resource::acquire_on(&Kind::Kde, bus.connect().await)
            .await
            .unwrap();
        let mut second = Resource::acquire_with_reason(
            &Kind::Kde,
            bus.connect().await,
            kde_reason(Some("a91c42e70b35".into())),
        )
        .await
        .unwrap();
        let reasons = requests
            .lock()
            .unwrap()
            .iter()
            .map(|(_, row)| row.2.clone())
            .collect::<Vec<_>>();
        assert_eq!(reasons[0], saved_reason);
        assert_eq!(first.state().await.unwrap(), "accepted");
        assert_eq!(second.state().await.unwrap(), "accepted");

        let first_cookie = requests.lock().unwrap()[0].0;
        requests
            .lock()
            .unwrap()
            .retain(|(cookie, _)| *cookie != first_cookie);
        assert!(
            first.state().await.is_err(),
            "the sibling's remaining request must not keep this resource accepted"
        );
        assert_eq!(second.state().await.unwrap(), "accepted");
        assert_ne!(reasons[0], reasons[1]);

        first.release().await.unwrap();
        second.release().await.unwrap();
        assert!(requests.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn logind_requests_idle_only_and_fd_is_close_on_exec() {
        use std::io::Read;
        let bus = Bus::start();
        let service = bus.connect().await;
        let calls = Arc::new(Mutex::new(vec![]));
        let peer = Arc::new(Mutex::new(None));
        service
            .object_server()
            .at(
                "/org/freedesktop/login1",
                Logind {
                    calls: calls.clone(),
                    peer: peer.clone(),
                },
            )
            .await
            .unwrap();
        service
            .request_name("org.freedesktop.login1")
            .await
            .unwrap();
        // First-run defaults must allow idle inhibition without listener confirmation.
        let defaults = crate::runtime::config::Config::default();
        let kind = super::super::select(&defaults.linux.backend, "Hyprland").unwrap();
        let mut r = Resource::acquire_on(&kind, bus.connect().await)
            .await
            .unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec![("idle".into(), APP_ID.into(), REASON.into(), "block".into())]
        );
        let fd = r.fd.as_ref().unwrap().as_raw_fd();
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        let mut peer = peer.lock().unwrap().take().unwrap();
        let mut byte = [0u8; 1];
        assert_eq!(
            peer.read(&mut byte).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        r.release().await.unwrap();
        // The bus may briefly retain the transferred FD. Only EOF proves that
        // all copies are closed; a readable socket could also contain data.
        let mut peer = tokio::net::UnixStream::from_std(peer).unwrap();
        let read = tokio::io::AsyncReadExt::read(&mut peer, &mut byte);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), read)
                .await
                .expect("inhibitor FD remained open")
                .unwrap(),
            0
        );
    }
    #[tokio::test]
    async fn gnome_exact_flag_cookie_and_sole_connection_cleanup() {
        let bus = Bus::start();
        let service = bus.connect().await;
        let calls = Arc::new(Mutex::new(vec![]));
        let released = Arc::new(Mutex::new(vec![]));
        service
            .object_server()
            .at(
                "/org/gnome/SessionManager",
                Gnome {
                    calls: calls.clone(),
                    released: released.clone(),
                    withhold_reply: false,
                    release_fail: Default::default(),
                },
            )
            .await
            .unwrap();
        service
            .request_name("org.gnome.SessionManager")
            .await
            .unwrap();
        let mut r = Resource::acquire_on(&Kind::Gnome, bus.connect().await)
            .await
            .unwrap();
        let name = r.conn.as_ref().unwrap().unique_name().unwrap().to_string();
        assert_eq!(r.state().await.unwrap(), "accepted");
        assert_eq!(
            *calls.lock().unwrap(),
            vec![(APP_ID.into(), 0, REASON.into(), 4)]
        );
        r.release().await.unwrap();
        assert_eq!(*released.lock().unwrap(), vec![7]);
        assert_eq!(r.state().await.unwrap(), "none");
        assert_disconnected(&service, &name).await;
    }
    #[tokio::test]
    async fn kde_pending_active_suppressed_and_service_loss() {
        let bus = Bus::start();
        let service = bus.connect().await;
        let calls = Arc::new(Mutex::new(vec![]));
        let flags = Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX));
        service
            .object_server()
            .at(
                "/org/kde/Solid/PowerManagement/PolicyAgent",
                Kde {
                    calls: calls.clone(),
                    flags: flags.clone(),
                    reason: Arc::new(Mutex::new(None)),
                },
            )
            .await
            .unwrap();
        service
            .request_name("org.kde.Solid.PowerManagement")
            .await
            .unwrap();
        let mut r = Resource::acquire_on(&Kind::Kde, bus.connect().await)
            .await
            .unwrap();
        assert_eq!(r.state().await.unwrap(), "pending");
        // Another query with unchanged PowerDevil lists must stay pending.
        assert_eq!(r.state().await.unwrap(), "pending");
        assert_eq!(*calls.lock().unwrap(), vec![1]);
        flags.store(3, Ordering::SeqCst);
        assert_eq!(r.state().await.unwrap(), "accepted");
        flags.store(0, Ordering::SeqCst);
        assert_eq!(r.state().await.unwrap(), "suppressed");
        assert_eq!(*calls.lock().unwrap(), vec![1]);
        flags.store(u32::MAX, Ordering::SeqCst);
        assert!(r.state().await.is_err());
        service
            .release_name("org.kde.Solid.PowerManagement")
            .await
            .unwrap();
        assert!(r.state().await.is_err());
        r.release().await.unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![1, 0]);
    }
    #[tokio::test]
    async fn failed_cookie_release_still_closes_sole_connection() {
        let bus = Bus::start();
        let service = bus.connect().await;
        let released = Arc::new(Mutex::new(vec![]));
        service
            .object_server()
            .at(
                "/org/gnome/SessionManager",
                Gnome {
                    calls: Default::default(),
                    released: released.clone(),
                    withhold_reply: false,
                    release_fail: Arc::new(AtomicBool::new(true)),
                },
            )
            .await
            .unwrap();
        service
            .request_name("org.gnome.SessionManager")
            .await
            .unwrap();
        let mut r = Resource::acquire_on(&Kind::Gnome, bus.connect().await)
            .await
            .unwrap();
        let name = r.conn.as_ref().unwrap().unique_name().unwrap().to_string();
        assert!(r.release().await.is_err());
        assert_eq!(*released.lock().unwrap(), vec![7]);
        assert_eq!(r.state().await.unwrap(), "none");
        assert_disconnected(&service, &name).await;
    }
    struct BusBackend {
        address: String,
    }
    #[async_trait::async_trait]
    impl crate::backend::PowerBackend for BusBackend {
        async fn acquire(
            &self,
            kind: &Kind,
        ) -> anyhow::Result<Box<dyn crate::backend::OwnedRequest>> {
            anyhow::ensure!(*kind == Kind::Gnome, "isolated backend only supports GNOME");
            let conn = zbus::connection::Builder::address(self.address.as_str())?
                .build()
                .await?;
            Ok(Box::new(crate::backend::Resource::Linux(
                Resource::acquire_on(kind, conn).await?,
            )))
        }
    }
    #[tokio::test]
    async fn worker_first_check_reports_lost_gnome_connection_as_relinquished() {
        let bus = Bus::start();
        let old_service = bus.connect().await;
        let old_releases = Arc::new(Mutex::new(vec![]));
        old_service
            .object_server()
            .at(
                "/org/gnome/SessionManager",
                Gnome {
                    calls: Default::default(),
                    released: old_releases.clone(),
                    withhold_reply: false,
                    release_fail: Arc::new(AtomicBool::new(true)),
                },
            )
            .await
            .unwrap();
        old_service
            .request_name("org.gnome.SessionManager")
            .await
            .unwrap();
        let replacement = bus.connect().await;
        let proxy = zbus::fdo::DBusProxy::new(&old_service).await.unwrap();
        let before = proxy.list_names().await.unwrap();
        let address = bus.address.clone();
        let replacement_releases = Arc::new(Mutex::new(vec![]));
        let mut worker_name = None;
        crate::controller::native_tests::assert_lost_request(
            Box::new(BusBackend { address }),
            async {
                let names = proxy.list_names().await.unwrap();
                let client = names
                    .iter()
                    .find(|name| name.starts_with(':') && !before.contains(name))
                    .expect("worker should own one isolated bus connection")
                    .clone();
                worker_name = Some(client.to_string());
                old_service
                    .release_name("org.gnome.SessionManager")
                    .await
                    .unwrap();
                replacement
                    .object_server()
                    .at(
                        "/org/gnome/SessionManager",
                        Gnome {
                            calls: Default::default(),
                            released: replacement_releases.clone(),
                            withhold_reply: false,
                            release_fail: Default::default(),
                        },
                    )
                    .await
                    .unwrap();
                replacement
                    .request_name("org.gnome.SessionManager")
                    .await
                    .unwrap();
            },
        )
        .await;

        assert_eq!(
            owner(&old_service, "org.gnome.SessionManager")
                .await
                .unwrap(),
            replacement.unique_name().unwrap().as_str()
        );
        assert_eq!(*old_releases.lock().unwrap(), vec![7]);
        assert!(replacement_releases.lock().unwrap().is_empty());
        let client = worker_name.unwrap();
        assert_disconnected(&old_service, &client).await;
    }
    #[tokio::test]
    async fn replacement_owner_cannot_receive_old_cookie_release() {
        let bus = Bus::start();
        let old = bus.connect().await;
        let released = Arc::new(Mutex::new(vec![]));
        old.object_server()
            .at(
                "/org/gnome/SessionManager",
                Gnome {
                    calls: Default::default(),
                    released: released.clone(),
                    withhold_reply: false,
                    release_fail: Default::default(),
                },
            )
            .await
            .unwrap();
        old.request_name("org.gnome.SessionManager").await.unwrap();
        let mut r = Resource::acquire_on(&Kind::Gnome, bus.connect().await)
            .await
            .unwrap();
        old.release_name("org.gnome.SessionManager").await.unwrap();
        let replacement = bus.connect().await;
        let wrong = Arc::new(Mutex::new(vec![]));
        replacement
            .object_server()
            .at(
                "/org/gnome/SessionManager",
                Gnome {
                    calls: Default::default(),
                    released: wrong.clone(),
                    withhold_reply: false,
                    release_fail: Default::default(),
                },
            )
            .await
            .unwrap();
        replacement
            .request_name("org.gnome.SessionManager")
            .await
            .unwrap();
        assert!(r.state().await.is_err());
        r.release().await.unwrap();
        assert_eq!(*released.lock().unwrap(), vec![7]);
        assert!(wrong.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn lost_acquire_reply_closes_uncertain_owner_connection() {
        let bus = Bus::start();
        let service = bus.connect().await;
        let calls = GnomeCalls::default();
        service
            .object_server()
            .at(
                "/org/gnome/SessionManager",
                Gnome {
                    calls: calls.clone(),
                    released: Default::default(),
                    withhold_reply: true,
                    release_fail: Default::default(),
                },
            )
            .await
            .unwrap();
        service
            .request_name("org.gnome.SessionManager")
            .await
            .unwrap();
        let conn = bus.connect().await;
        let name = conn.unique_name().unwrap().to_string();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            Resource::acquire_on(&Kind::Gnome, conn),
        )
        .await
        .expect("GNOME acquisition did not enforce its deadline");
        assert!(matches!(result, Err(e) if e.is::<tokio::time::error::Elapsed>()));
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_disconnected(&service, &name).await;
    }
}
