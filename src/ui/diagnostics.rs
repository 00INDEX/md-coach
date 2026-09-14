//! Lifecycle and bounded tool-activity diagnostics. No prompts, answers, private
//! reasoning, notebook contents, raw RPC frames or credentials are recorded.
use serde_json::{json, Value};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

static PATH: OnceLock<PathBuf> = OnceLock::new();
static WRITE_LOCK: Mutex<()> = Mutex::new(());

pub fn install(root: &Path) {
    let directory = root.join("runtime/logs");
    let _ = std::fs::create_dir_all(&directory);
    let _ = PATH.set(directory.join("coach.jsonl"));
    std::panic::set_hook(Box::new(|info| {
        let location = info.location().map(|location| json!({"file":location.file(),"line":location.line(),"column":location.column()}));
        let trace = std::backtrace::Backtrace::force_capture().to_string();
        event(
            "panic",
            json!({"location":location,"thread":std::thread::current().name(),
            "backtrace":trace.chars().take(20000).collect::<String>()}),
        );
    }));
    event("startup", json!({}));
}

pub fn event(name: &str, detail: Value) {
    let Some(path) = PATH.get() else {
        return;
    };
    let Ok(_guard) = WRITE_LOCK.lock() else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 1024 * 1024) {
        let previous = path.with_file_name("coach.previous.jsonl");
        if !previous.exists() || std::fs::remove_file(&previous).is_ok() {
            let _ = std::fs::rename(path, previous);
        }
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
    {
        let _ = writeln!(
            file,
            "{}",
            json!({"at_unix_ms":now,"pid":std::process::id(),"event":name,"detail":detail})
        );
    }
}
