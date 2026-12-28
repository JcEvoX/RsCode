//! Per-user `Software\Classes` protocol registration, with the previous handler saved for restoration.

use std::path::Path;

use futures::channel::oneshot;
use serde_json::Value;
use windows_registry::{CURRENT_USER, Key, Type};

use super::{RegistryHandler, RegistryValue, off_thread, windows_protocol_command};

const URL_PROTOCOL_VALUE: &str = "URL Protocol";

pub(super) fn attach(scheme: &str, previous: Option<Value>) -> oneshot::Receiver<Result<Value, String>> {
    let scheme = scheme.to_owned();
    off_thread(move || attach_now(&scheme, previous.as_ref()))
}

fn attach_now(scheme: &str, previous: Option<&Value>) -> Result<Value, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let command = windows_protocol_command(&executable);
    let base = key_path(scheme);
    let (captured, current_command) = capture(&base);
    let previous = if current_command.as_deref().is_some_and(is_our_command) {
        previous.cloned().unwrap_or(Value::Null)
    } else {
        serde_json::to_value(captured).map_err(|error| error.to_string())?
    };
    let key = CURRENT_USER.create(&base).map_err(|error| format!("creating {base}: {error}"))?;
    key.set_string("", format!("{} URL", crate::product::name_long())).map_err(|error| format!("setting {base}: {error}"))?;
    key.set_string(URL_PROTOCOL_VALUE, "").map_err(|error| format!("setting {URL_PROTOCOL_VALUE}: {error}"))?;
    let command_key = CURRENT_USER.create(format!(r"{base}\shell\open\command")).map_err(|error| format!("creating {base}\\shell\\open\\command: {error}"))?;
    command_key.set_string("", command).map_err(|error| format!("setting {base}\\shell\\open\\command: {error}"))?;
    Ok(previous)
}

pub(super) fn detach(scheme: &str, previous: Value) -> oneshot::Receiver<Result<(), String>> {
    let scheme = scheme.to_owned();
    off_thread(move || detach_now(&scheme, &previous))
}

fn detach_now(scheme: &str, previous: &Value) -> Result<(), String> {
    if previous.is_null() {
        let base = key_path(scheme);
        let (_, current_command) = capture(&base);
        if current_command.as_deref().is_some_and(is_our_command) {
            let _ = CURRENT_USER.remove_tree(&base);
        }
        return Ok(());
    }
    let previous: RegistryHandler = serde_json::from_value(previous.clone()).map_err(|error| error.to_string())?;
    let base = key_path(scheme);
    let (_, current_command) = capture(&base);
    if !current_command.as_deref().is_some_and(is_our_command) {
        return Ok(());
    }
    if !previous.key_existed {
        let _ = CURRENT_USER.remove_tree(&base);
        return Ok(());
    }
    let Ok(key) = CURRENT_USER.open(&base) else { return Ok(()) };
    restore_value(&key, "", previous.name.as_ref())?;
    restore_value(&key, URL_PROTOCOL_VALUE, previous.url_protocol.as_ref())?;
    match previous.command.as_ref() {
        Some(value) => {
            let command_key = CURRENT_USER.create(format!(r"{base}\shell\open\command")).map_err(|error| format!("creating {base}\\shell\\open\\command: {error}"))?;
            restore_value(&command_key, "", Some(value))?;
        }
        None => {
            if let Ok(command_key) = CURRENT_USER.open(format!(r"{base}\shell\open\command")) {
                let _ = command_key.remove_value("");
            }
        }
    }
    Ok(())
}

fn key_path(scheme: &str) -> String {
    format!(r"Software\Classes\{scheme}")
}

fn capture(base: &str) -> (RegistryHandler, Option<String>) {
    let Ok(key) = CURRENT_USER.open(base) else { return (RegistryHandler::default(), None) };
    let (command, current_command) = match CURRENT_USER.open(format!(r"{base}\shell\open\command")).ok().and_then(|key| read_value(&key, "")) {
        Some((value, text)) => (Some(value), text),
        None => (None, None),
    };
    (
        RegistryHandler {
            key_existed: true,
            name: read_value(&key, "").map(|(value, _)| value),
            url_protocol: read_value(&key, URL_PROTOCOL_VALUE).map(|(value, _)| value),
            command,
        },
        current_command,
    )
}

fn read_value(key: &Key, name: &str) -> Option<(RegistryValue, Option<String>)> {
    let value = key.get_value(name).ok()?;
    let text = String::try_from(value.clone()).ok();
    Some((RegistryValue { kind: u32::from(value.ty()), bytes: value.to_vec() }, text))
}

fn restore_value(key: &Key, name: &str, value: Option<&RegistryValue>) -> Result<(), String> {
    match value {
        Some(value) => key.set_bytes(name, Type::from(value.kind), &value.bytes).map_err(|error| format!("restoring {name}: {error}")),
        None => {
            let _ = key.remove_value(name);
            Ok(())
        }
    }
}

fn is_our_command(command: &str) -> bool {
    let Some((registered, arguments)) = command.strip_prefix('"').and_then(|command| command.split_once('"')) else { return false };
    if !arguments.split_whitespace().next().is_some_and(|argument| argument == "--open-url") {
        return false;
    }
    let Ok(executable) = std::env::current_exe() else { return false };
    if executable.as_path() == Path::new(registered) {
        return true;
    }
    same_file::Handle::from_path(registered)
        .ok()
        .zip(same_file::Handle::from_path(executable).ok())
        .is_some_and(|(registered, executable)| registered == executable)
}
