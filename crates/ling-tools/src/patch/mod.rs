// 补丁解析和文本匹配改编自 OpenAI Codex，Apache-2.0，许可见同目录 LICENSE。
mod parser;
mod streaming_parser;
mod seek_sequence;
mod text_file;
mod file_update;
use std::path::Path;
use anyhow::{Context, Result, bail};
use parser::Hunk;

struct ApplyPatchArgs {
    hunks: Vec<Hunk>,
}
#[derive(Clone, Copy)]
enum ApplyPatchFileUpdateMode { NormalizeToLf, PreserveLineEndings }
#[derive(Debug, thiserror::Error)]
enum ApplyPatchError { #[error("{0}")] ComputeReplacements(String) }

pub fn apply(cwd: &Path, patch: &str) -> Result<String> {
    let args = parser::parse_patch(patch)?;
    let mut changes = Vec::new();
    for hunk in args.hunks {
        match hunk {
            Hunk::AddFile { path, contents } => {
                let path = cwd.join(path);
                if path.exists() { bail!("新增文件已存在：{}", path.display()); }
                changes.push((path, Some(contents), None));
            }
            Hunk::DeleteFile { path } => {
                let path = cwd.join(path); std::fs::metadata(&path).context("待删除文件不存在")?;
                changes.push((path, None, None));
            }
            Hunk::UpdateFile { path, move_path, chunks } => {
                let path = cwd.join(path);
                let original = std::fs::read_to_string(&path)?;
                let mut source = text_file::SourceFile::parse(&original);
                let mode = if original.contains('\r') { ApplyPatchFileUpdateMode::PreserveLineEndings } else { ApplyPatchFileUpdateMode::NormalizeToLf };
                let replacements = file_update::compute_replacements(&source.line_texts(), &path.to_string_lossy(), &chunks, mode)?;
                source.apply_replacements(&replacements);
                changes.push((path, Some(source.into_contents()), move_path.map(|p| cwd.join(p))));
            }
        }
    }
    let mut summary = Vec::new();
    for (path, contents, moved) in changes {
        if let Some(contents) = contents {
            let dest = moved.as_ref().unwrap_or(&path);
            if let Some(parent) = dest.parent() { std::fs::create_dir_all(parent)?; }
            std::fs::write(dest, contents)?;
            if moved.is_some() && dest != &path { std::fs::remove_file(&path)?; }
            summary.push(format!("已写入 {}", dest.display()));
        } else { std::fs::remove_file(&path)?; summary.push(format!("已删除 {}", path.display())); }
    }
    Ok(summary.join("\n"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multiple_file_patch() {
        let dir = std::env::temp_dir().join(format!("ling-patch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        apply(&dir, "*** Begin Patch\n*** Add File: a.txt\n+hello\n*** Add File: b.txt\n+second\n*** End Patch").unwrap();
        apply(&dir, "*** Begin Patch\n*** Update File: a.txt\n@@\n-hello\n+你好\n*** Delete File: b.txt\n*** End Patch").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "你好\n");
        assert!(!dir.join("b.txt").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
