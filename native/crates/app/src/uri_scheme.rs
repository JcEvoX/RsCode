//! Runtime registration of the configurable application URI scheme.
//!
//! `workbench.authentication.uriScheme` is read when the app starts and whenever the setting changes. The
//! configured scheme is owned by RSCode in the current user's application associations, with the previous handler
//! saved so changing the setting back restores it.

#[cfg(any(target_os = "linux", target_os = "windows"))]
use futures::channel::oneshot;
use gpui::App;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use storage::state::FileStorage;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;
#[cfg(target_os = "windows")]
use self::windows as platform;

/// A port-owned key in `User/globalStorage/storage.json`, read before any window exists.
const STORAGE_KEY: &str = "rscode.authenticationUriScheme";

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Registration {
    scheme: String,
    previous: Value,
}

#[derive(Debug)]
struct Request {
    user_data: PathBuf,
    scheme: String,
}

#[derive(Default)]
struct Queue {
    request: Option<Request>,
    running: bool,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue { request: None, running: false });

/// Registers `scheme` for this user and restores the handler of the previously configured scheme.
pub(crate) fn sync(user_data: &Path, scheme: &str, packaged: bool, cx: &mut App) {
    // Unit tests run in parallel and must not change the machine's associations.
    if cfg!(test) || !packaged {
        return;
    }
    let start = {
        let mut queue = QUEUE.lock().unwrap();
        queue.request = Some(Request { user_data: user_data.to_owned(), scheme: scheme.to_owned() });
        let start = !queue.running;
        queue.running = true;
        start
    };
    if !start {
        return;
    }
    cx.spawn(async move |_| loop {
        let request = {
            let mut queue = QUEUE.lock().unwrap();
            match queue.request.take() {
                Some(request) => request,
                None => {
                    queue.running = false;
                    break;
                }
            }
        };
        register(request).await;
    })
    .detach();
}

async fn register(request: Request) {
    let state_file = crate::windows_state::storage_file(&request.user_data);
    if let Some(parent) = state_file.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        eprintln!("[uriScheme] creating {}: {error}", parent.display());
        return;
    }
    let saved = read_registration(&state_file);
    if let Some(older) = saved.as_ref().filter(|registration| registration.scheme != request.scheme) {
        let restored = match platform::detach(&older.scheme, older.previous.clone()).await {
            Ok(result) => result,
            Err(_) => Err("the registration worker stopped".to_owned()),
        };
        if let Err(error) = restored {
            eprintln!("[uriScheme] restoring {}: {error}", older.scheme);
            return;
        }
        if let Err(error) = clear_registration(&state_file) {
            eprintln!("[uriScheme] clearing the restored {} registration: {error}", older.scheme);
            return;
        }
    }
    let saved_previous = saved.as_ref().filter(|registration| registration.scheme == request.scheme).map(|registration| registration.previous.clone());
    let previous = match platform::previous(&request.scheme, saved_previous).await {
        Ok(Ok(previous)) => previous,
        Ok(Err(error)) => {
            eprintln!("[uriScheme] reading the handler for {}: {error}", request.scheme);
            return;
        }
        Err(_) => {
            eprintln!("[uriScheme] reading the handler for {}: the registration worker stopped", request.scheme);
            return;
        }
    };
    let registration = Registration { scheme: request.scheme.clone(), previous };
    if let Err(error) = write_registration(&state_file, &registration) {
        eprintln!("[uriScheme] saving recovery data for {}: {error}", request.scheme);
        return;
    }
    match platform::attach(&request.scheme).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("[uriScheme] registering {}: {error}", request.scheme),
        Err(_) => eprintln!("[uriScheme] registering {}: the registration worker stopped", request.scheme),
    }
}

fn write_registration(state_file: &Path, registration: &Registration) -> Result<(), String> {
    let value = serde_json::to_value(registration).expect("a URI scheme registration serializes");
    FileStorage::open(state_file).try_set_item(STORAGE_KEY, Some(value)).map_err(|error| error.to_string())
}

fn clear_registration(state_file: &Path) -> Result<(), String> {
    let mut storage = FileStorage::open(state_file);
    if storage.get_item(STORAGE_KEY).is_none() {
        return Ok(());
    }
    storage.try_set_item(STORAGE_KEY, None).map_err(|error| error.to_string())
}

fn read_registration(state_file: &Path) -> Option<Registration> {
    let storage = FileStorage::open(state_file);
    let value = storage.get_item(STORAGE_KEY)?.clone();
    serde_json::from_value(value).ok()
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn off_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> oneshot::Receiver<T> {
    let (sender, receiver) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    receiver
}

#[cfg(any(target_os = "linux", test))]
fn desktop_entry_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character => escaped.push(character),
        }
    }
    escaped
}

#[cfg(any(target_os = "linux", test))]
fn desktop_executable(executable: &Path) -> String {
    let mut argument = String::from("\"");
    for character in executable.to_string_lossy().chars() {
        match character {
            '\\' => argument.push_str("\\\\"),
            '"' => argument.push_str("\\\""),
            '`' => argument.push_str("\\`"),
            '$' => argument.push_str("\\$"),
            '%' => argument.push_str("%%"),
            character => argument.push(character),
        }
    }
    argument.push('"');
    format!("{} --open-url %U", desktop_entry_escape(&argument))
}

#[cfg(any(target_os = "linux", test))]
fn desktop_entry(executable: &Path, scheme: &str, name: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nVersion=1.0\nName={name} URI Handler\nComment=Open {name} authentication and extension URIs\nExec={}\nTerminal=false\nNoDisplay=true\nMimeType=x-scheme-handler/{scheme};\n",
        desktop_executable(executable),
    )
}

#[cfg(any(target_os = "linux", test))]
fn mimeapps_default(contents: &str, mime_type: &str) -> Option<String> {
    let mut default_section = false;
    for line in contents.lines() {
        let trimmed = line.trim();
        if let Some(section) = trimmed.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
            default_section = section == "Default Applications";
        } else if default_section
            && let Some((key, value)) = trimmed.split_once('=')
            && key.trim_end() == mime_type
        {
            return value.trim_start().split(';').find(|entry| !entry.is_empty()).map(str::to_owned);
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn line_ending(line: &str) -> &'static str {
    if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        ""
    }
}

#[cfg(any(target_os = "linux", test))]
fn set_mimeapps_default(contents: &str, mime_type: &str, handler: &str) -> String {
    let mut lines: Vec<String> = contents.split_inclusive('\n').map(str::to_owned).collect();
    let mut default_heading = None;
    let mut replacement = None;
    let mut in_default = false;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(section) = trimmed.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
            in_default = section == "Default Applications";
            if in_default {
                default_heading = Some(index);
            }
        } else if in_default
            && let Some((key, _)) = trimmed.split_once('=')
            && key.trim_end() == mime_type
        {
            replacement = Some((index, key.trim_end().to_owned(), line_ending(line)));
            break;
        }
    }
    if let Some((index, key, ending)) = replacement {
        lines[index] = format!("{key}={handler};{ending}");
        return lines.concat();
    }
    if let Some(index) = default_heading {
        if line_ending(&lines[index]).is_empty() {
            lines[index].push('\n');
        }
        lines.insert(index + 1, format!("{mime_type}={handler};\n"));
        return lines.concat();
    }
    let mut result = contents.to_owned();
    if !result.is_empty() && !result.ends_with('\n') {
        result.push('\n');
    }
    if !result.is_empty() {
        result.push('\n');
    }
    result.push_str(&format!("[Default Applications]\n{mime_type}={handler};\n"));
    result
}

#[cfg(any(target_os = "linux", test))]
fn remove_mimeapps_association(contents: &str, mime_type: &str, handler: &str) -> Option<String> {
    let mut group = "";
    let mut changed = false;
    let mut output = String::with_capacity(contents.len());
    for line in contents.split_inclusive('\n') {
        let trimmed = line.trim();
        if let Some(section) = trimmed.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
            group = section;
        } else if matches!(group, "Default Applications" | "Added Associations")
            && let Some((key, value)) = trimmed.split_once('=')
            && key.trim_end() == mime_type
        {
            let mut entries: Vec<&str> = value.trim_start().split(';').filter(|entry| !entry.is_empty()).collect();
            let before = entries.len();
            entries.retain(|entry| *entry != handler);
            if entries.len() != before {
                changed = true;
                if entries.is_empty() {
                    continue;
                }
                output.push_str(key);
                output.push('=');
                output.push_str(&entries.join(";"));
                output.push(';');
                output.push_str(line_ending(line));
                continue;
            }
        }
        output.push_str(line);
    }
    changed.then_some(output)
}

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct RegistryValue {
    kind: u32,
    bytes: Vec<u8>,
}

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
struct RegistryHandler {
    key_existed: bool,
    name: Option<RegistryValue>,
    url_protocol: Option<RegistryValue>,
    command: Option<RegistryValue>,
}

#[cfg(any(target_os = "windows", test))]
fn windows_protocol_command(executable: &Path) -> String {
    format!("\"{}\" --open-url \"%1\"", executable.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_linux_handler_quotes_the_executable_and_its_scheme() {
        let entry = desktop_entry(Path::new("/opt/RSCode $100%/rscode"), "vscode", "RSCode");
        assert!(entry.contains("Exec=\"/opt/RSCode \\\\$100%%/rscode\" --open-url %U\n"));
        assert!(entry.contains("MimeType=x-scheme-handler/vscode;\n"));
    }

    #[test]
    fn a_linux_handler_applies_desktop_entry_and_exec_escaping() {
        let entry = desktop_entry(Path::new("/opt/RSCode $`\"\\100%/rscode"), "vscode", "RSCode");
        assert!(entry.contains(r#"Exec="/opt/RSCode \\$\\`\\"\\\\100%%/rscode" --open-url %U"#));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn glib_parses_the_linux_handler_exec_line() {
        let executable = "/opt/RSCode $`\"\\100%/rscode";
        let entry = desktop_entry(Path::new(executable), "vscode", "RSCode");
        let file = gtk::glib::KeyFile::new();
        file.load_from_data(&entry, gtk::glib::KeyFileFlags::NONE).unwrap();
        let exec = file.string("Desktop Entry", "Exec").unwrap();
        let arguments: Vec<String> = gtk::glib::shell_parse_argv(exec.as_str()).unwrap().into_iter().map(|argument| argument.to_string_lossy().into_owned()).collect();
        // shell_parse_argv does not expand desktop-entry field codes, so `%` stays doubled.
        assert_eq!(arguments, ["/opt/RSCode $`\"\\100%%/rscode", "--open-url", "%U"]);
    }

    #[test]
    fn linux_mimeapps_edits_keep_other_associations() {
        let original = "[Default Applications]\ntext/plain=other.desktop;\n[Added Associations]\ntext/plain=other.desktop;\n";
        let added = set_mimeapps_default(original, "x-scheme-handler/vscode", "rscode-uri-handler.desktop");
        assert!(added.contains("text/plain=other.desktop;\n"));
        assert!(added.contains("x-scheme-handler/vscode=rscode-uri-handler.desktop;\n"));
        assert_eq!(mimeapps_default(&added, "x-scheme-handler/vscode").as_deref(), Some("rscode-uri-handler.desktop"));
        assert_eq!(
            remove_mimeapps_association(&added, "x-scheme-handler/vscode", "rscode-uri-handler.desktop").as_deref(),
            Some(original),
        );
    }

    #[test]
    fn a_windows_handler_passes_the_url_through_the_open_url_flag() {
        assert_eq!(windows_protocol_command(Path::new(r"C:\Program Files\RSCode\rscode.exe")), r#""C:\Program Files\RSCode\rscode.exe" --open-url "%1""#);
    }

    #[test]
    fn a_windows_handler_backup_round_trips_through_storage_json() {
        let backup = RegistryHandler {
            key_existed: true,
            name: Some(RegistryValue { kind: 1, bytes: vec![b'V', 0, b'S', 0] }),
            url_protocol: Some(RegistryValue { kind: 1, bytes: vec![0, 0] }),
            command: None,
        };
        let json = serde_json::to_value(&backup).unwrap();
        assert_eq!(serde_json::from_value::<RegistryHandler>(json).unwrap(), backup);
    }
}
