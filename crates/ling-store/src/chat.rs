use crate::{Record, Store};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{fs, io::Write, path::{Path, PathBuf}};

impl Store {
    pub fn home(&self) -> &Path { &self.home }
    pub fn segment(&self) -> u64 { self.inner.lock().unwrap().segment }
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        use rusqlite::OptionalExtension;
        Ok(self.inner.lock().unwrap().db.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0)).optional()?)
    }
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.inner.lock().unwrap().db.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![key,value])?; Ok(())
    }
    pub(crate) fn segment_paths(home: &Path) -> Result<Vec<(u64,PathBuf)>> {
        let mut paths=Vec::new();
        for entry in fs::read_dir(home.join("chat").join("segments"))? {
            let path=entry?.path();
            if path.extension().is_some_and(|e|e=="jsonl") && let Some(n)=path.file_stem().and_then(|s|s.to_str()).and_then(|s|s.parse().ok()) { paths.push((n,path)); }
        }
        paths.sort_by_key(|(n,_)|*n); Ok(paths)
    }
    pub fn all_records(&self) -> Result<Vec<Record>> {
        let inner=self.inner.lock().unwrap();
        if self.task_id.is_some() { return Self::read_path(&self.path(inner.segment)); }
        let mut records=Vec::new();
        for (_,p) in Self::segment_paths(&self.home)? { records.extend(Self::read_path(&p)?); }
        Ok(records)
    }
    pub fn rotate(&self, instructions: &str, handoff: &Value) -> Result<()> {
        ensure!(self.task_id.is_none(),"只有前台聊天可以换段");
        let mut inner=self.inner.lock().unwrap();
        let next=inner.segment+1; let seq=inner.seq+1;
        let record=Record{seq,time:chrono::Utc::now().to_rfc3339(),kind:"segment_started".into(),data:json!({"instructions":instructions,"handoff":handoff})};
        let text=self.redact(&serde_json::to_string(&record)?);
        let path=self.path(next); let pending=path.with_extension("pending");
        let mut f=fs::File::create(&pending)?; writeln!(f,"{text}")?; f.sync_all()?;
        fs::rename(pending,path)?;
        inner.segment=next; inner.seq=seq;
        inner.db.execute("INSERT INTO meta(key,value) VALUES('last_seq',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[seq.to_string()])?; Ok(())
    }
    pub fn search_chat(&self, args: &Value) -> Result<Value> {
        let _lock=self.inner.lock().unwrap();
        let mut db=Connection::open(self.home.join("chat").join("index.sqlite"))?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS messages(seq INTEGER PRIMARY KEY,segment INTEGER NOT NULL,time TEXT NOT NULL,role TEXT NOT NULL,text TEXT NOT NULL);
            CREATE VIRTUAL TABLE IF NOT EXISTS chat_fts USING fts5(text,content='messages',content_rowid='seq',tokenize='trigram');
            CREATE TABLE IF NOT EXISTS cursors(segment INTEGER PRIMARY KEY,seq INTEGER NOT NULL);")?;
        if db.pragma_query_value(None,"user_version",|r|r.get::<_,i64>(0))? == 0 {
            db.execute_batch("BEGIN; DELETE FROM chat_fts; DELETE FROM messages; DELETE FROM cursors; PRAGMA user_version=1; COMMIT;")?;
        }
        for (segment,path) in Self::segment_paths(&self.home)? {
            let cursor=db.query_row("SELECT seq FROM cursors WHERE segment=?1",[segment],|r|r.get::<_,u64>(0)).unwrap_or(0);
            let records=Self::read_path(&path)?;
            let end=records.last().map_or(cursor,|r|r.seq);
            if end==cursor {continue;}
            let tx=db.transaction()?;
            for r in records.into_iter().filter(|r|r.seq>cursor&&(matches!(r.kind.as_str(),"user"|"assistant")||(r.kind=="input"&&r.data["item"]["kind"]=="notification"))) {
                let (role,text)=if r.kind=="input" {("system",r.data["item"]["text"].as_str().unwrap_or_default())}else{(r.kind.as_str(),r.data["text"].as_str().unwrap_or_default())};
                tx.execute("INSERT OR IGNORE INTO messages VALUES(?1,?2,?3,?4,?5)",params![r.seq,segment,r.time,role,text])?;
                tx.execute("INSERT INTO chat_fts(rowid,text) VALUES(?1,?2)",params![r.seq,text])?;
            }
            tx.execute("INSERT INTO cursors VALUES(?1,?2) ON CONFLICT(segment) DO UPDATE SET seq=excluded.seq",params![segment,end])?; tx.commit()?;
        }
        if let Some(segment)=args["segment"].as_u64() {
            let path=self.home.join("chat").join("segments").join(format!("{segment:04}.jsonl"));
            ensure!(path.exists(),"聊天段不存在");
            let note=Self::read_path(&path)?.into_iter().rev().find(|r|r.kind=="handoff").map(|r|r.data).unwrap_or(json!({"text":"这一段尚未写交接笔记"}));
            return Ok(note);
        }
        let row=|r:&rusqlite::Row<'_>| -> rusqlite::Result<Value> {
            let seq:u64=r.get(0)?;let segment:u64=r.get(1)?;let time:String=r.get(2)?;
            Ok(json!({"anchor":format!("[段 {segment} #{seq} · {time}]"),"segment":segment,"seq":seq,"time":time,"role":r.get::<_,String>(3)?,"text":r.get::<_,String>(4)?}))
        };
        if let Some(anchor)=args["around"].as_str() {
            let seq=anchor.split('#').nth(1).and_then(|s|s.split(|c:char|!c.is_ascii_digit()).next()).and_then(|s|s.parse::<u64>().ok()).context("锚点应包含 #消息号")?;
            let mut stmt=db.prepare("SELECT * FROM (SELECT * FROM messages WHERE seq<=?1 ORDER BY seq DESC LIMIT 4) UNION SELECT * FROM (SELECT * FROM messages WHERE seq>?1 ORDER BY seq LIMIT 3) ORDER BY seq")?;
            return Ok(Value::Array(stmt.query_map([seq],row)?.collect::<Result<Vec<_>,_>>()?));
        }
        let query=args["query"].as_str().context("请提供 query、around 或 segment")?;
        ensure!(!query.trim().is_empty(),"搜索内容不能为空");
        let (sql,term)=if query.chars().count()<3 {
            ("SELECT * FROM messages WHERE text LIKE ?1 ESCAPE '\\' ORDER BY seq DESC LIMIT 20",format!("%{}%",query.replace('\\',"\\\\").replace('%',"\\%").replace('_',"\\_")))
        } else {("SELECT m.* FROM chat_fts JOIN messages m ON m.seq=chat_fts.rowid WHERE chat_fts MATCH ?1 ORDER BY bm25(chat_fts) LIMIT 20",format!("\"{}\"",query.replace('"',"\"\"")))};
        let mut stmt=db.prepare(sql)?;
        Ok(Value::Array(stmt.query_map([term],row)?.collect::<Result<Vec<_>,_>>()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn step3_fts_chinese_search() {
        let d=tempfile::tempdir().unwrap();let s=Store::open(d.path(),"").unwrap();
        let first=s.append("user",json!({"text":"我喜欢简短的回答，记住这个偏好"})).unwrap();
        s.rotate("前缀",&json!({"text":"交接"})).unwrap();
        s.append("assistant",json!({"text":"继续聊"})).unwrap();
        assert_eq!(s.search_chat(&json!({"query":"简短的回答"})).unwrap()[0]["seq"],first.seq);
        assert_eq!(s.search_chat(&json!({"query":"偏好"})).unwrap()[0]["segment"],1);
        assert_eq!(s.search_chat(&json!({"around":format!("[段 1 #{}]",first.seq)})).unwrap().as_array().unwrap().len(),2);
        fs::remove_file(d.path().join("chat").join("index.sqlite")).unwrap();
        assert_eq!(s.search_chat(&json!({"query":"简短的回答"})).unwrap()[0]["seq"],first.seq);
    }
}
