// 档案首行可声明名字，其余 Markdown 正文原位插回模板。进程内只读一次。
use std::{fs, path::Path, sync::LazyLock};

struct Profile {
    name: String,
    call: String,
    owner_name: String,
    identity: String,
    owner: String,
}

fn card(root: &Path, file: &str, default: &str) -> String {
    fs::read_to_string(root.join(file)).unwrap_or_else(|_| default.into())
}

fn field<'a>(text: &'a str, key: &str, default: &'a str) -> &'a str {
    text.lines().find_map(|l| l.strip_prefix(key)).map(str::trim).unwrap_or(default)
}

fn body(text: &str) -> &str {
    text.strip_prefix("---\n").and_then(|s| s.split_once("\n---\n")).map_or(text, |(_,b)| b).trim_end_matches(['\r','\n'])
}

const ID: &str = include_str!("../../../profiles/default/identity.md");
const OWNER: &str = include_str!("../../../profiles/default/owner.md");

impl Profile {
    fn load(root: &Path) -> Self {
        let id = card(root, "identity.md", ID);
        let owner = card(root, "owner.md", OWNER);
        let value = |s: &str, key: &str, base: &str| field(s, key, field(base,key,"")).to_owned();
        Self {
            name: value(&id,"name:",ID),
            call: value(&owner,"call:",OWNER),
            owner_name: value(&owner,"owner:",OWNER),
            identity: body(&id).into(),
            owner: body(&owner).into(),
        }
    }
    fn render(&self, text: &str) -> String {
        text.replace("{{identity}}",&self.identity).replace("{{owner}}",&self.owner)
            .replace("{{name}}",&self.name).replace("{{owner.call}}",&self.call)
            .replace("{{owner.name}}",&self.owner_name)
    }
}

static PROFILE: LazyLock<Profile> = LazyLock::new(|| Profile::load(&crate::home().unwrap_or_default().join("profile")));
pub fn render(text: &str) -> String { PROFILE.render(text) }
pub fn call() -> &'static str { &PROFILE.call }
/// 某个数据目录里档案的名字（语音唤醒词就用它，不单独设置）
pub fn name_at(home: &Path) -> String {
    let card = card(&home.join("profile"), "identity.md", ID);
    field(&card, "name:", field(ID, "name:", "")).to_owned()
}

#[test]
fn override_cards() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("identity.md"), "---\nname: 测试\n---\n我是{{name}}").unwrap();
    fs::write(tmp.path().join("owner.md"), "---\ncall: 主人\nowner: 小明\n---\n{{owner.call}}是{{owner.name}}").unwrap();
    assert_eq!(Profile::load(tmp.path()).render("{{identity}}，{{owner}}"), "我是测试，主人是小明");
}

use serde_json::Value;
pub fn fill(value: &mut Value) {
        match value {
            Value::String(s) if s.contains("{{") => *s = render(s),
            Value::Object(map) => map.values_mut().for_each(fill),
            Value::Array(items) => items.iter_mut().for_each(fill),
            _ => {}
        }
    }
