//! Request-owned private notebook. Tools have no path argument and can only
//! edit this draft; the controller alone commits verified content to deck cache.

use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

const MAX_NOTES: usize = super::cache::MAX_MARKDOWN_BYTES;
const MAX_EDIT: usize = 12 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub struct Notebook {
    directory: PathBuf,
    original_hash: String,
    current_hash: Mutex<String>,
}

impl std::fmt::Debug for Notebook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Notebook { private draft }")
    }
}

pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

pub fn definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition { name: "deck_memory_read", description: "Read a portion of this request's private deck notebook. Only read when necessary; current cached notes are already in context. Line numbers are one-based. No other files can be read.",
            input_schema: json!({"type":"object","properties":{"start_line":{"type":"integer","minimum":1},"max_lines":{"type":"integer","minimum":1,"maximum":80}},"required":["start_line","max_lines"],"additionalProperties":false}) },
        ToolDefinition { name: "deck_memory_edit", description: "Replace one exact, unique existing passage in the private deck notebook. Supply only the changed passage, not the entire document. Empty new_text deletes that passage. This edits a draft committed only after the current answer completes successfully.",
            input_schema: json!({"type":"object","properties":{"old_text":{"type":"string","minLength":1,"maxLength":12288},"new_text":{"type":"string","maxLength":12288}},"required":["old_text","new_text"],"additionalProperties":false}) },
        ToolDefinition { name: "deck_memory_append", description: "Append new reusable knowledge to the private deck notebook. Supply only the new short passage. Do not repeat existing notes or record transient duel state.",
            input_schema: json!({"type":"object","properties":{"text":{"type":"string","minLength":1,"maxLength":12288}},"required":["text"],"additionalProperties":false}) },
    ]
}

pub fn known_tool(name: &str) -> bool {
    matches!(
        name,
        "deck_memory_read" | "deck_memory_edit" | "deck_memory_append"
    )
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn plain_path(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    true
}

impl Notebook {
    pub fn new(notes: &str) -> Result<Self, &'static str> {
        if notes.is_empty() || notes.len() > MAX_NOTES {
            return Err("卡组笔记大小无效");
        }
        let directory = std::env::temp_dir().join(format!(
            "md-coach-notebook-{}-{}-{}",
            std::process::id(),
            crate::timestamp_ms(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).map_err(|_| "无法创建笔记编辑副本")?;
        let hash = digest(notes);
        let notebook = Self {
            directory,
            original_hash: hash.clone(),
            current_hash: Mutex::new(hash),
        };
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(notebook.path())
            .map_err(|_| "无法创建笔记编辑副本")?;
        file.write_all(notes.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|_| "无法保存笔记编辑副本")?;
        Ok(notebook)
    }

    fn path(&self) -> PathBuf {
        self.directory.join("notes.md")
    }

    fn read_verified(&self, hash: &str) -> Result<String, &'static str> {
        for path in [&self.directory, &self.path()] {
            let meta = fs::symlink_metadata(path).map_err(|_| "笔记副本不可用")?;
            if !plain_path(&meta) {
                return Err("笔记副本路径已改变");
            }
        }
        let meta = fs::metadata(self.path()).map_err(|_| "笔记副本不可用")?;
        if !meta.is_file() || meta.len() > MAX_NOTES as u64 {
            return Err("笔记副本大小无效");
        }
        let mut notes = String::new();
        fs::File::open(self.path())
            .map_err(|_| "笔记副本不可读")?
            .take(MAX_NOTES as u64 + 1)
            .read_to_string(&mut notes)
            .map_err(|_| "笔记副本不可读")?;
        if notes.len() > MAX_NOTES {
            return Err("笔记副本大小无效");
        }
        if digest(&notes) != hash {
            return Err("笔记副本已有其他修改，未覆盖");
        }
        Ok(notes)
    }

    pub fn changed_notes(&self) -> Result<Option<String>, &'static str> {
        let hash = self.current_hash.lock().map_err(|_| "笔记副本状态不可用")?;
        let notes = self.read_verified(&hash)?;
        Ok((*hash != self.original_hash).then_some(notes))
    }

    pub fn call(&self, tool: &str, arguments: &Value) -> Result<Value, &'static str> {
        let mut hash = self.current_hash.lock().map_err(|_| "笔记副本状态不可用")?;
        let notes = self.read_verified(&hash)?;
        let next = match tool {
            "deck_memory_read" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Read {
                    start_line: usize,
                    max_lines: usize,
                }
                let args: Read =
                    serde_json::from_value(arguments.clone()).map_err(|_| "读取参数无效")?;
                if args.start_line == 0 || !(1..=80).contains(&args.max_lines) {
                    return Err("读取行数无效");
                }
                let lines: Vec<_> = notes.lines().collect();
                let start = args.start_line - 1;
                if start > lines.len() {
                    return Err("起始行超出笔记范围");
                }
                let mut selected = Vec::new();
                let mut bytes = 0;
                for line in lines.iter().skip(start).take(args.max_lines) {
                    if bytes + line.len() + 1 > MAX_EDIT {
                        break;
                    }
                    bytes += line.len() + 1;
                    selected.push(*line);
                }
                return Ok(
                    json!({"start_line":args.start_line,"total_lines":lines.len(),"returned_lines":selected.len(),"text":selected.join("\n")}),
                );
            }
            "deck_memory_edit" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Edit {
                    old_text: String,
                    new_text: String,
                }
                let args: Edit =
                    serde_json::from_value(arguments.clone()).map_err(|_| "编辑参数无效")?;
                if args.old_text.is_empty()
                    || args.old_text.len() > MAX_EDIT
                    || args.new_text.len() > MAX_EDIT
                {
                    return Err("请只提交需要修改的短段落");
                }
                if notes.find(&args.old_text).is_none()
                    || notes.find(&args.old_text) != notes.rfind(&args.old_text)
                {
                    return Err("原文未唯一匹配，请读取相关段落后重试");
                }
                notes.replacen(&args.old_text, &args.new_text, 1)
            }
            "deck_memory_append" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Append {
                    text: String,
                }
                let args: Append =
                    serde_json::from_value(arguments.clone()).map_err(|_| "追加参数无效")?;
                if args.text.trim().is_empty() || args.text.len() > MAX_EDIT {
                    return Err("请只提交需要追加的短段落");
                }
                format!("{}\n\n{}\n", notes.trim_end(), args.text.trim())
            }
            _ => return Err("没有这个笔记工具"),
        };
        if next.trim().is_empty()
            || next.len() > MAX_NOTES
            || next
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Err("编辑后的笔记为空、过长或含控制字符");
        }
        if next == notes {
            return Ok(json!({"changed":false}));
        }
        let temporary = self.directory.join("notes.tmp");
        let mut created = false;
        let result = (|| {
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)
                .map_err(|_| "无法保存笔记编辑")?;
            created = true;
            file.write_all(next.as_bytes())
                .and_then(|()| file.sync_all())
                .map_err(|_| "无法保存笔记编辑")?;
            drop(file);
            self.read_verified(&hash)?;
            fs::rename(&temporary, self.path()).map_err(|_| "无法保存笔记编辑")?;
            Ok::<_, &'static str>(())
        })();
        if result.is_err() && created {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        *hash = digest(&next);
        Ok(json!({"changed":true,"saved_to_draft":true,"bytes":next.len()}))
    }
}

impl Drop for Notebook {
    fn drop(&mut self) {
        // Remove only the two files owned by this object, never recurse through
        // caller-supplied paths or delete a directory containing unexpected data.
        if fs::symlink_metadata(&self.directory).is_ok_and(|m| plain_path(&m)) {
            let _ = fs::remove_file(self.path());
            let _ = fs::remove_file(self.directory.join("notes.tmp"));
            let _ = fs::remove_dir(&self.directory);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_only_matching_passages_and_returns_no_complete_document() {
        let notebook = Notebook::new("原段落\n\n保留的来源：https://example.org").unwrap();
        let path = notebook.path();
        let reply = notebook
            .call(
                "deck_memory_edit",
                &json!({"old_text":"原段落","new_text":"修正段落"}),
            )
            .unwrap();
        assert_eq!(reply["changed"], true);
        assert!(!reply.to_string().contains("来源"));
        notebook
            .call("deck_memory_append", &json!({"text":"新增联动"}))
            .unwrap();
        let notes = notebook.changed_notes().unwrap().unwrap();
        assert!(notes.contains("修正段落"));
        assert!(notes.contains("保留的来源"));
        assert!(notes.contains("新增联动"));
        assert_eq!(fs::read_to_string(&path).unwrap(), notes);
        drop(notebook);
        assert!(!path.exists());
    }

    #[test]
    fn rejects_path_arguments_ambiguous_edits_and_external_changes() {
        let notebook = Notebook::new("重复\n重复\n其他").unwrap();
        assert!(notebook
            .call(
                "deck_memory_edit",
                &json!({"old_text":"重复","new_text":"更改"})
            )
            .is_err());
        assert!(notebook
            .call(
                "deck_memory_edit",
                &json!({"old_text":"其他","new_text":"更改","path":"../other"})
            )
            .is_err());
        assert!(notebook
            .call("deck_memory_append", &json!({"text":"","path":"secret"}))
            .is_err());
        assert_eq!(notebook.changed_notes().unwrap(), None);
        let read = notebook
            .call("deck_memory_read", &json!({"start_line":3,"max_lines":1}))
            .unwrap();
        assert_eq!(read["text"], "其他");
        fs::write(notebook.path(), "外部变更").unwrap();
        assert!(notebook
            .call("deck_memory_append", &json!({"text":"不覆盖"}))
            .is_err());
        assert_eq!(fs::read_to_string(notebook.path()).unwrap(), "外部变更");
    }
}
