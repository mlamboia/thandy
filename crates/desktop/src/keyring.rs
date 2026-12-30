//! OS keyring access for the vault. On Linux this uses the freedesktop Secret
//! Service API exposed by GNOME Keyring and by KWallet with Secret Service
//! enabled.

#![cfg_attr(test, allow(dead_code))]

pub const SERVICE: &str = "thandy";
pub const ACCOUNT: &str = "secret-vault-key";

/// Store a secret in the OS keyring. Returns `Ok(())` only when it was accepted.
pub fn store(account: &str, secret: &str) -> Result<(), String> {
    platform::store(account, secret)
}

/// Look up a secret. Returns `Ok(None)` when absent and `Err` on backend failure.
pub fn lookup(account: &str) -> Result<Option<String>, String> {
    platform::lookup(account)
}

/// Delete a secret. Missing secrets are already considered deleted.
#[allow(dead_code)]
pub fn delete(account: &str) -> Result<(), String> {
    platform::delete(account)
}

/// Return the name of the OS keyring backend for this platform.
pub fn backend_name() -> &'static str {
    platform::NAME
}

/// Check whether the OS keyring is expected to be reachable.
#[allow(dead_code)]
pub fn available() -> bool {
    platform::available()
}

#[cfg(target_os = "linux")]
mod platform {
    use std::collections::HashMap;

    use zbus::blocking::{Connection, Proxy, fdo::DBusProxy};
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

    use super::SERVICE;

    pub(super) const NAME: &str = "secret-service";
    const DESTINATION: &str = "org.freedesktop.secrets";
    const SERVICE_PATH: &str = "/org/freedesktop/secrets";
    const SERVICE_IFACE: &str = "org.freedesktop.Secret.Service";
    const COLLECTION_IFACE: &str = "org.freedesktop.Secret.Collection";
    const ITEM_IFACE: &str = "org.freedesktop.Secret.Item";
    const NO_OBJECT: &str = "/";

    type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);
    type Items = (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>);

    #[allow(dead_code)]
    pub(super) fn available() -> bool {
        let Ok(connection) = Connection::session() else {
            return false;
        };
        let Ok(bus) = DBusProxy::new(&connection) else {
            return false;
        };

        bus.name_has_owner(DESTINATION.try_into().expect("valid D-Bus service name"))
            .unwrap_or(false)
            || bus
                .list_activatable_names()
                .is_ok_and(|names| names.iter().any(|name| name.as_str() == DESTINATION))
    }

    pub(super) fn store(account: &str, secret: &str) -> Result<(), String> {
        let connection = connect()?;
        let service = proxy(&connection, SERVICE_PATH, SERVICE_IFACE)?;

        // Resolve /org/freedesktop/secrets/aliases/default before unlocking it.
        let collection: OwnedObjectPath = service
            .call("ReadAlias", &("default",))
            .map_err(|error| dbus_error("read default collection alias", error))?;
        if collection.as_str() == NO_OBJECT {
            return Err("Secret Service has no default collection".to_owned());
        }
        let collection_proxy = proxy(&connection, collection.as_str(), COLLECTION_IFACE)?;
        if collection_proxy
            .get_property::<bool>("Locked")
            .map_err(|error| dbus_error("check collection lock", error))?
        {
            unlock(&service, std::slice::from_ref(&collection))?;
        }

        let session = open_session(&service)?;
        let properties = item_properties(account);
        let encoded: Secret = (
            session,
            Vec::new(),
            secret.as_bytes().to_vec(),
            "text/plain".to_owned(),
        );
        let (item, prompt): (OwnedObjectPath, OwnedObjectPath) = collection_proxy
            .call("CreateItem", &(properties, encoded, true))
            .map_err(|error| dbus_error("store item", error))?;
        require_no_prompt("store item", &prompt)?;
        if item.as_str() == NO_OBJECT {
            return Err("Secret Service did not create an item".to_owned());
        }
        Ok(())
    }

    pub(super) fn lookup(account: &str) -> Result<Option<String>, String> {
        let connection = connect()?;
        let service = proxy(&connection, SERVICE_PATH, SERVICE_IFACE)?;
        let (mut unlocked, mut locked) = search(&service, account)?;
        if unlocked.is_empty() && !locked.is_empty() {
            unlock(&service, &locked)?;
            (unlocked, locked) = search(&service, account)?;
        }

        let Some(item) = unlocked.first() else {
            return if locked.is_empty() {
                Ok(None)
            } else {
                Err("Secret Service item is locked".to_owned())
            };
        };
        let session = open_session(&service)?;
        let item = proxy(&connection, item.as_str(), ITEM_IFACE)?;
        let secret: Secret = item
            .call("GetSecret", &(&session,))
            .map_err(|error| dbus_error("read item", error))?;
        decode_secret(&session, secret).map(Some)
    }

    #[allow(dead_code)]
    pub(super) fn delete(account: &str) -> Result<(), String> {
        let connection = connect()?;
        let service = proxy(&connection, SERVICE_PATH, SERVICE_IFACE)?;
        let (mut unlocked, mut locked) = search(&service, account)?;
        if !locked.is_empty() {
            unlock(&service, &locked)?;
            (unlocked, locked) = search(&service, account)?;
            if !locked.is_empty() {
                return Err("Secret Service could not unlock all matching items".to_owned());
            }
        }

        for item in unlocked {
            let item = proxy(&connection, item.as_str(), ITEM_IFACE)?;
            let prompt: OwnedObjectPath = match item.call("Delete", &()) {
                Err(zbus::Error::MethodError(name, ..))
                    if name.as_str() == "org.freedesktop.Secret.Error.NoSuchObject"
                        || name.as_str() == "org.freedesktop.DBus.Error.UnknownObject" =>
                {
                    continue;
                }
                result => result.map_err(|error| dbus_error("delete item", error))?,
            };
            require_no_prompt("delete item", &prompt)?;
        }
        Ok(())
    }

    fn connect() -> Result<Connection, String> {
        Connection::session().map_err(|error| dbus_error("connect to session bus", error))
    }

    fn proxy<'a>(
        connection: &Connection,
        path: &'a str,
        interface: &'a str,
    ) -> Result<Proxy<'a>, String> {
        Proxy::new(connection, DESTINATION, path, interface)
            .map_err(|error| dbus_error("create proxy", error))
    }

    fn open_session(service: &Proxy<'_>) -> Result<OwnedObjectPath, String> {
        // The Secret Service session belongs to this short-lived bus connection.
        let (_, session): (OwnedValue, OwnedObjectPath) = service
            .call("OpenSession", &("plain", Value::from("")))
            .map_err(|error| dbus_error("open session", error))?;
        if session.as_str() == NO_OBJECT {
            return Err("Secret Service did not open a plain session".to_owned());
        }
        Ok(session)
    }

    fn search(service: &Proxy<'_>, account: &str) -> Result<Items, String> {
        service
            .call("SearchItems", &(attributes(account),))
            .map_err(|error| dbus_error("search for items", error))
    }

    fn unlock(service: &Proxy<'_>, paths: &[OwnedObjectPath]) -> Result<(), String> {
        let (_, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = service
            .call("Unlock", &(paths,))
            .map_err(|error| dbus_error("unlock objects", error))?;
        require_no_prompt("unlock objects", &prompt)
    }

    fn require_no_prompt(operation: &str, prompt: &OwnedObjectPath) -> Result<(), String> {
        if prompt.as_str() == NO_OBJECT {
            Ok(())
        } else {
            Err(format!(
                "Secret Service requires an interactive prompt to {operation}"
            ))
        }
    }

    fn attributes(account: &str) -> HashMap<&str, &str> {
        HashMap::from([("service", SERVICE), ("account", account)])
    }

    fn item_properties(account: &str) -> HashMap<&'static str, Value<'_>> {
        HashMap::from([
            (
                "org.freedesktop.Secret.Item.Label",
                Value::from("Thandy secret vault key"),
            ),
            (
                "org.freedesktop.Secret.Item.Attributes",
                Value::from(attributes(account)),
            ),
        ])
    }

    fn decode_secret(session: &OwnedObjectPath, secret: Secret) -> Result<String, String> {
        let (secret_session, parameters, value, _) = secret;
        if &secret_session != session || !parameters.is_empty() {
            return Err("Secret Service returned an invalid plain session secret".to_owned());
        }
        String::from_utf8(value).map_err(|_| "Secret Service item is not valid UTF-8".to_owned())
    }

    fn dbus_error(operation: &str, error: zbus::Error) -> String {
        format!("Secret Service could not {operation}: {error}")
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::keyring::{ACCOUNT, backend_name};

        #[test]
        fn uses_the_secret_service_backend_and_vault_attributes() {
            assert_eq!(backend_name(), "secret-service");
            assert_eq!(
                attributes(ACCOUNT),
                HashMap::from([("service", "thandy"), ("account", "secret-vault-key")])
            );
            assert_eq!(attributes("another account")["account"], "another account");
        }

        #[test]
        fn rejects_interactive_prompts() {
            let no_prompt = OwnedObjectPath::try_from("/").unwrap();
            let prompt = OwnedObjectPath::try_from("/org/freedesktop/secrets/prompt/1").unwrap();

            assert!(require_no_prompt("unlock objects", &no_prompt).is_ok());
            assert!(require_no_prompt("unlock objects", &prompt).is_err());
        }

        #[test]
        fn decodes_plain_secrets_without_trimming() {
            let session = OwnedObjectPath::try_from("/org/freedesktop/secrets/session/1").unwrap();
            let secret = (
                session.clone(),
                vec![],
                b"value\n".to_vec(),
                "text/plain".into(),
            );
            let invalid = (session.clone(), vec![], vec![0xff], "text/plain".into());

            assert_eq!(decode_secret(&session, secret).unwrap(), "value\n");
            assert!(decode_secret(&session, invalid).is_err());
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    pub(super) const NAME: &str = "unavailable";
    const ERROR: &str = "No OS keyring backend is implemented on this platform";

    #[allow(dead_code)]
    pub(super) fn available() -> bool {
        false
    }

    pub(super) fn store(_account: &str, _secret: &str) -> Result<(), String> {
        Err(ERROR.to_owned())
    }

    pub(super) fn lookup(_account: &str) -> Result<Option<String>, String> {
        Err(ERROR.to_owned())
    }

    pub(super) fn delete(_account: &str) -> Result<(), String> {
        Err(ERROR.to_owned())
    }
}
