use std::collections::HashMap;
use std::time::Duration;
use tracing::debug;
use zbus::zvariant::{DynamicType, Value};

const NOTIFY_SERVICE: &str = "org.freedesktop.Notifications";
const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFY_IFACE: &str = "org.freedesktop.Notifications";
const NOTIFY_APP_NAME: &str = "Controid";
const NOTIFY_APP_ICON: &str = "controid";
const NOTIFY_EXPIRE_TIMEOUT_MS: i32 = 5000;
const DBUS_CALL_TIMEOUT: Duration = Duration::from_secs(2);

pub struct DesktopNotifier;

fn flatten_actions<'a>(actions: &[(&'a str, &'a str)]) -> Vec<&'a str> {
    let mut flat = Vec::with_capacity(actions.len() * 2);
    for &(id, label) in actions {
        flat.push(id);
        flat.push(label);
    }
    flat
}

fn build_notify_hints(
    urgency: u8,
    include_desktop_entry: bool,
) -> HashMap<&'static str, Value<'static>> {
    let mut hints: HashMap<&'static str, Value<'static>> = HashMap::new();
    hints.insert("urgency", Value::U8(urgency));
    if include_desktop_entry {
        hints.insert("desktop-entry", Value::Str(NOTIFY_APP_ICON.into()));
    }
    hints
}

async fn call_notifications_method<B>(
    conn: &zbus::Connection,
    method: &str,
    body: &B,
) -> Option<zbus::Message>
where
    B: serde::Serialize + DynamicType,
{
    let call = conn.call_method(
        Some(NOTIFY_SERVICE),
        NOTIFY_PATH,
        Some(NOTIFY_IFACE),
        method,
        body,
    );

    match tokio::time::timeout(DBUS_CALL_TIMEOUT, call).await {
        Ok(Ok(reply)) => Some(reply),
        Ok(Err(err)) => {
            debug!(method, error = %err, "desktop notification D-Bus call failed");
            None
        }
        Err(_) => {
            debug!(method, "desktop notification D-Bus call timed out");
            None
        }
    }
}

async fn call_notify(
    conn: &zbus::Connection,
    app_name: &str,
    replaces_id: u32,
    summary: &str,
    body: &str,
    actions: &[(&str, &str)],
    hints: HashMap<&str, Value<'_>>,
) -> Option<u32> {
    let flat_actions = flatten_actions(actions);
    let args = (
        app_name,
        replaces_id,
        NOTIFY_APP_ICON,
        summary,
        body,
        flat_actions,
        hints,
        NOTIFY_EXPIRE_TIMEOUT_MS,
    );

    let reply = call_notifications_method(conn, "Notify", &args).await?;
    match reply.body().deserialize::<u32>() {
        Ok(id) => Some(id),
        Err(err) => {
            debug!(error = %err, "desktop notification reply decode failed");
            None
        }
    }
}

pub fn notify_fire_and_forget(conn: zbus::Connection, summary: &str, body: &str, urgency: u8) {
    let summary = summary.to_owned();
    let body = body.to_owned();

    tokio::spawn(async move {
        let hints = build_notify_hints(urgency, false);
        let _ = call_notify(
            &conn,
            NOTIFY_APP_NAME,
            0,
            summary.as_str(),
            body.as_str(),
            &[],
            hints,
        )
        .await;
    });
}

/// Sends or replaces a mirrored Android notification via `org.freedesktop.Notifications.Notify`
/// and returns the desktop notification ID assigned by the notification daemon.
pub async fn notify_mirror(
    conn: &zbus::Connection,
    app_name: &str,
    replaces_id: u32,
    summary: &str,
    body: &str,
    actions: &[(&str, &str)],
    urgency: u8,
) -> Option<u32> {
    let hints = build_notify_hints(urgency, true);
    call_notify(conn, app_name, replaces_id, summary, body, actions, hints).await
}

/// Closes an active desktop notification via `org.freedesktop.Notifications.CloseNotification`.
pub async fn close_notification(conn: &zbus::Connection, notification_id: u32) {
    let _ = call_notifications_method(conn, "CloseNotification", &(notification_id,)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::net::UnixStream;
    use zbus::zvariant::OwnedValue;

    #[derive(Debug, Default, Clone)]
    struct RecordedNotify {
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        urgency: Option<u8>,
        desktop_entry: Option<String>,
        timeout: i32,
    }

    #[derive(Default)]
    struct MockNotificationsState {
        next_id: u32,
        notifies: Vec<RecordedNotify>,
        closed_ids: Vec<u32>,
    }

    struct MockNotifications {
        state: Arc<Mutex<MockNotificationsState>>,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl MockNotifications {
        #[allow(clippy::too_many_arguments)]
        async fn notify(
            &self,
            app_name: String,
            replaces_id: u32,
            app_icon: String,
            summary: String,
            body: String,
            actions: Vec<String>,
            hints: HashMap<String, OwnedValue>,
            expire_timeout: i32,
        ) -> u32 {
            let urgency = hints.get("urgency").and_then(|v| u8::try_from(v).ok());
            let desktop_entry = hints
                .get("desktop-entry")
                .and_then(|v| <&str>::try_from(v).ok().map(str::to_owned));

            let mut guard = self.state.lock().unwrap();
            guard.next_id += 1;
            let assigned_id = if replaces_id != 0 {
                replaces_id
            } else {
                guard.next_id
            };
            guard.notifies.push(RecordedNotify {
                app_name,
                replaces_id,
                app_icon,
                summary,
                body,
                actions,
                urgency,
                desktop_entry,
                timeout: expire_timeout,
            });
            assigned_id
        }

        async fn close_notification(&self, id: u32) {
            self.state.lock().unwrap().closed_ids.push(id);
        }
    }

    async fn mock_dbus_pair() -> (
        zbus::Connection,
        zbus::Connection,
        Arc<Mutex<MockNotificationsState>>,
    ) {
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        let guid = "0123456789abcdef0123456789abcdef";
        let state = Arc::new(Mutex::new(MockNotificationsState::default()));

        let server_fut = zbus::connection::Builder::authenticated_socket(server_sock, guid)
            .unwrap()
            .serve_at(
                NOTIFY_PATH,
                MockNotifications {
                    state: Arc::clone(&state),
                },
            )
            .unwrap()
            .build();
        let client_fut =
            zbus::connection::Builder::authenticated_socket(client_sock, guid)
                .unwrap()
                .build();

        let (server_conn, client_conn) = tokio::try_join!(server_fut, client_fut).unwrap();
        (client_conn, server_conn, state)
    }

    #[test]
    fn flatten_actions_encodes_id_label_pairs() {
        assert!(flatten_actions(&[]).is_empty());
        assert_eq!(flatten_actions(&[("reply", "Reply")]), vec!["reply", "Reply"]);
        assert_eq!(
            flatten_actions(&[
                ("reply", "Reply"),
                ("mark_read", "Mark as read"),
                ("open", "Open"),
            ]),
            vec!["reply", "Reply", "mark_read", "Mark as read", "open", "Open"]
        );
    }

    #[test]
    fn build_notify_hints_sets_expected_entries() {
        let basic = build_notify_hints(2, false);
        assert_eq!(basic.get("urgency"), Some(&Value::U8(2)));
        assert!(!basic.contains_key("desktop-entry"));

        let mirrored = build_notify_hints(1, true);
        assert_eq!(mirrored.get("urgency"), Some(&Value::U8(1)));
        assert_eq!(
            mirrored.get("desktop-entry"),
            Some(&Value::Str("controid".into()))
        );
    }

    #[tokio::test]
    async fn notify_mirror_and_close_roundtrip_over_dbus() {
        let (client_conn, _server_conn, state) = mock_dbus_pair().await;

        let id = notify_mirror(
            &client_conn,
            "Signal",
            0,
            "Alice",
            "Hello from phone",
            &[("reply_0", "Reply"), ("dismiss_1", "Dismiss")],
            1,
        )
        .await;
        assert_eq!(id, Some(1));

        let replaced = notify_mirror(
            &client_conn,
            "Signal",
            1,
            "Alice",
            "Updated message",
            &[],
            2,
        )
        .await;
        assert_eq!(replaced, Some(1));

        close_notification(&client_conn, 1).await;

        let guard = state.lock().unwrap();
        assert_eq!(guard.notifies.len(), 2);
        assert_eq!(guard.notifies[0].app_name, "Signal");
        assert_eq!(guard.notifies[0].replaces_id, 0);
        assert_eq!(guard.notifies[0].app_icon, "controid");
        assert_eq!(guard.notifies[0].summary, "Alice");
        assert_eq!(guard.notifies[0].body, "Hello from phone");
        assert_eq!(
            guard.notifies[0].actions,
            vec!["reply_0", "Reply", "dismiss_1", "Dismiss"]
        );
        assert_eq!(guard.notifies[0].urgency, Some(1));
        assert_eq!(guard.notifies[0].desktop_entry.as_deref(), Some("controid"));
        assert_eq!(guard.notifies[0].timeout, 5000);

        assert_eq!(guard.notifies[1].replaces_id, 1);
        assert!(guard.notifies[1].actions.is_empty());
        assert_eq!(guard.notifies[1].urgency, Some(2));
        assert_eq!(guard.closed_ids, vec![1]);
    }

    #[tokio::test]
    async fn notify_fire_and_forget_delivers_expected_payload() {
        let (client_conn, _server_conn, state) = mock_dbus_pair().await;
        notify_fire_and_forget(client_conn, "Controid Alert", "Connected", 2);

        for _ in 0..50 {
            if !state.lock().unwrap().notifies.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let guard = state.lock().unwrap();
        assert_eq!(guard.notifies.len(), 1);
        assert_eq!(guard.notifies[0].app_name, "Controid");
        assert_eq!(guard.notifies[0].replaces_id, 0);
        assert_eq!(guard.notifies[0].app_icon, "controid");
        assert_eq!(guard.notifies[0].summary, "Controid Alert");
        assert_eq!(guard.notifies[0].body, "Connected");
        assert!(guard.notifies[0].actions.is_empty());
        assert_eq!(guard.notifies[0].urgency, Some(2));
        assert_eq!(guard.notifies[0].desktop_entry, None);
        assert_eq!(guard.notifies[0].timeout, 5000);
    }

    #[tokio::test]
    async fn notify_mirror_and_close_do_not_panic_on_closed_connection() {
        let (client_conn, server_conn, _state) = mock_dbus_pair().await;
        drop(server_conn);
        client_conn.clone().close().await.ok();

        let id = notify_mirror(
            &client_conn,
            "Signal",
            0,
            "Alice",
            "Unreachable",
            &[("open", "Open")],
            1,
        )
        .await;
        assert_eq!(id, None);

        close_notification(&client_conn, 42).await;
    }
}
