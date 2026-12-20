use anyhow::{Result, ensure};
use crossterm::{cursor::{Hide, MoveTo, Show}, event::{self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind}, execute, queue, style::{Attribute, Print, ResetColor, SetAttribute, SetStyle}, terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen}};
use serde_json::Value;
use std::{io::{self, IsTerminal, Write}, sync::{Arc, atomic::{AtomicBool, Ordering}}, thread, time::Duration};
use tokio::sync::mpsc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use crate::{markdown,rich::{self,Line}};

struct Entry { who: String, text: String, rendered:Option<(usize,Vec<Line>)> }
pub use ling_protocol::HISTORY_LIMIT as CHAT_LIMIT;
pub struct Screen {
    active: bool, width: usize, height: usize, entries: Vec<Entry>, stream: Option<usize>,
    input: String, cursor: usize, history: Vec<String>, history_index: usize, draft: String,
    status: String, failed:bool, scroll: usize, body_len: usize, return_row: usize, previous: Vec<Line>, pub dirty: bool,
    /// 上一帧输入框的位置（第一行在屏幕第几行、从输入的第几行画起、每行多宽），鼠标点输入框时换算光标
    input_area: (usize, usize, usize),
    /// 窗口大小变了：下次画之前整屏清掉，并按终端当时的实际大小重画（只重画每一行的话，拉宽缩窄后旧画面会残留）
    resized: bool,
    /// 开着子任务页时（/tasks）画它，不画聊天
    pub tasks: Option<crate::tasks_view::TasksView>,
}
pub struct InputReader { stop: Arc<AtomicBool>, handle: Option<thread::JoinHandle<()>> }
impl InputReader {
    pub fn start() -> (Self,mpsc::UnboundedReceiver<io::Result<Event>>) {
        let (tx,rx)=mpsc::unbounded_channel();let stop=Arc::new(AtomicBool::new(false));let stopped=stop.clone();
        let handle=thread::spawn(move|| {
            while !stopped.load(Ordering::Relaxed) {
                match event::poll(Duration::from_millis(100)) {
                    Ok(false)=>continue,
                    Ok(true)=>{let event=event::read();let failed=event.is_err();if tx.send(event).is_err()||failed{break;}},
                    Err(e)=>{let _=tx.send(Err(e));break;},
                }
            }
        });
        (Self{stop,handle:Some(handle)},rx)
    }
}
impl Drop for InputReader {
    fn drop(&mut self) {self.stop.store(true,Ordering::Relaxed);if let Some(handle)=self.handle.take(){let _=handle.join();}}
}
impl Screen {
    fn new(width:usize,height:usize)->Self {
        Self{active:false,width,height,entries:Vec::new(),stream:None,input:String::new(),cursor:0,history:Vec::new(),history_index:0,draft:String::new(),status:"● 已连接 · 空闲".into(),failed:false,scroll:0,body_len:0,return_row:0,previous:Vec::new(),dirty:true,tasks:None,input_area:(usize::MAX,0,1),resized:false}
    }
    pub fn enter()->Result<Self> {
        ensure!(io::stdin().is_terminal()&&io::stdout().is_terminal(),"交互聊天需要终端；单句聊天可用 ling \"一句话\"");
        let (width,height)=terminal::size()?;
        terminal::enable_raw_mode()?;
        let mut screen=Self::new(usize::from(width),usize::from(height));screen.active=true;
        execute!(io::stdout(),EnterAlternateScreen,ResetColor,EnableBracketedPaste,EnableMouseCapture,Hide,Clear(ClearType::All),MoveTo(0,0))?;
        let mut out=io::stdout();out.write_all(b"\x1b[?1007l")?;out.flush()?;
        Ok(screen)
    }
    pub fn add(&mut self,who:&str,text:&str) {
        self.entries.push(Entry{who:who.into(),text:text.into(),rendered:None});self.dirty=true;
        while self.entries.iter().filter(|e|matches!(e.who.as_str(),"你"|"LING")).count()>CHAT_LIMIT {
            let index=self.entries.iter().position(|e|matches!(e.who.as_str(),"你"|"LING")).unwrap();
            self.entries.remove(index);self.stream=self.stream.and_then(|i|if i==index{None}else{Some(if i>index{i-1}else{i})});
        }
    }
    pub fn load_history(&mut self,records:Vec<ling_store::Record>) {
        self.entries.retain(|e|!matches!(e.who.as_str(),"你"|"LING"));self.stream=None;
        for r in records {self.add(if r.kind=="user"{r.data["agent_label"].as_str().unwrap_or("你")}else{"LING"},r.data["text"].as_str().unwrap_or_default());}
        self.body_len=0;self.scroll=0;self.dirty=true;
    }
    pub fn draft_text(&self)->&str {&self.input}
    /// 子任务页里的按键：Resize 两边都要跟着变
    pub fn tasks_input(&mut self,event:Event)->Option<crate::tasks_view::Action> {
        self.dirty=true;
        if let Event::Resize(w,h)=event {self.resize(w,h);return None;}
        let height=self.height;
        self.tasks.as_mut()?.input(event,height)
    }
    fn resize(&mut self,w:u16,h:u16) {self.width=usize::from(w);self.height=usize::from(h);self.previous.clear();self.resized=true;self.dirty=true;}
    pub fn close_tasks(&mut self) {self.tasks=None;self.previous.clear();self.dirty=true;}
    pub fn restore_draft(&mut self,text:&str) {self.input.clear();self.cursor=0;self.insert(text);self.history_index=self.history.len();self.draft=self.input.clone();}
    pub fn fail_reply(&mut self,text:&str) {
        if let Some(i)=self.stream.take(){self.entries[i].text.push_str("\n\n[本次回复未完成]");self.entries[i].rendered=None;}
        self.failed=true;self.add("错误",text);self.status("● 已连接 · 本次未完成");
    }
    pub fn status(&mut self,text:&str) {self.status=text.into();self.dirty=true;}
    pub fn start_reply(&mut self) {
        self.failed=false;self.add("LING","");self.stream=Some(self.entries.len()-1);self.status("● 已连接 · 正在思考");
    }
    pub fn delta(&mut self,text:&str) {
        if self.stream.is_none(){self.start_reply();}
        let entry=&mut self.entries[self.stream.unwrap()];entry.text.push_str(text);entry.rendered=None;self.dirty=true;
    }
    pub fn retry(&mut self,text:&str) {
        if let Some(i)=self.stream {self.entries[i].text.clear();self.entries[i].rendered=None;}
        self.status(text);
    }
    pub fn finish_reply(&mut self,text:&str) {
        if self.failed {self.stream=None;return;}
        if let Some(i)=self.stream.take() {
            if !text.is_empty(){self.entries[i].text=text.into();self.entries[i].rendered=None;}
        }else if !text.is_empty(){self.add("LING",text);}
        self.status("● 已连接 · 空闲");
    }
    fn insert(&mut self,text:&str) {
        let text=text.replace("\r\n","\n").replace('\r',"\n");
        let text:String=text.chars().filter(|c|!c.is_control()||matches!(c,'\n'|'\t')).collect();
        self.input.insert_str(self.cursor,&text);self.cursor+=text.len();self.dirty=true;
    }
    /// 光标往左跳一个词（先跳过空白；中文一个字算一个词）
    fn previous_word(&self)->usize {
        let parts:Vec<_>=self.input[..self.cursor].split_word_bound_indices().collect();
        let mut i=parts.len();
        while i>0&&parts[i-1].1.trim().is_empty() {i-=1;}
        if i>0 {parts[i-1].0} else {0}
    }
    fn next_word(&self)->usize {
        let mut end=self.cursor;
        for (i,part) in self.input[self.cursor..].split_word_bound_indices() {end=self.cursor+i+part.len();if !part.trim().is_empty(){break;}}
        end
    }
    /// 鼠标点在输入框里：换算成光标位置
    fn click_input(&mut self,row:usize,column:usize) {
        let (top,first,width)=self.input_area;
        if row<top||column<7 {return;}
        let line=row-top+first;let column=column-7;
        let spots=positions(&self.input,width);
        if let Some(&(byte,_,_))=spots.iter().filter(|(_,l,c)|*l==line&&*c<=column).last().or_else(||spots.last().filter(|(_,l,_)|*l<line)) {self.cursor=byte;}
    }
    fn previous_boundary(&self)->usize {self.input[..self.cursor].grapheme_indices(true).last().map_or(0,|(i,_)|i)}
    fn next_boundary(&self)->usize {self.cursor+self.input[self.cursor..].graphemes(true).next().map_or(0,str::len)}
    pub fn input(&mut self,event:Event)->Option<String> {
        self.dirty=true;
        match event {
            Event::Resize(w,h)=>self.resize(w,h),
            Event::Paste(text)=>self.insert(&text),
            Event::Mouse(mouse)=>match mouse.kind {
                MouseEventKind::ScrollUp=>self.scroll=self.scroll.saturating_add(3).min(self.body_len),
                MouseEventKind::ScrollDown=>self.scroll=self.scroll.saturating_sub(3),
                MouseEventKind::Down(MouseButton::Left) if usize::from(mouse.row)==self.return_row&&self.scroll>0=>self.scroll=0,
                MouseEventKind::Down(MouseButton::Left)=>self.click_input(usize::from(mouse.row),usize::from(mouse.column)),
                _=>{},
            },
            Event::Key(key) if key.kind!=KeyEventKind::Release=>{
                let control=key.modifiers.contains(KeyModifiers::CONTROL);
                let alt=key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    // 常见终端编辑键：Option/Alt+←→ 或 Alt+b/f 跳词，Option/Alt+退格 或 Ctrl+W 删一个词，Ctrl+A/E 行首行尾，Ctrl+K 删到行尾
                    KeyCode::Left|KeyCode::Char('b') if alt=>self.cursor=self.previous_word(),
                    KeyCode::Right|KeyCode::Char('f') if alt=>self.cursor=self.next_word(),
                    KeyCode::Backspace if alt=>{let start=self.previous_word();self.input.drain(start..self.cursor);self.cursor=start;},
                    KeyCode::Char('w') if control=>{let start=self.previous_word();self.input.drain(start..self.cursor);self.cursor=start;},
                    KeyCode::Char('a') if control=>self.cursor=self.input[..self.cursor].rfind('\n').map_or(0,|i|i+1),
                    KeyCode::Char('e') if control=>self.cursor=self.input[self.cursor..].find('\n').map_or(self.input.len(),|i|self.cursor+i),
                    KeyCode::Char('k') if control=>{let end=self.input[self.cursor..].find('\n').map_or(self.input.len(),|i|self.cursor+i);self.input.drain(self.cursor..end);},
                    KeyCode::Char(_) if alt=>{},
                    KeyCode::Char('c') if control=>return Some("/stop".into()),
                    KeyCode::Char('d') if control&&self.input.is_empty()=>return Some("/exit".into()),
                    KeyCode::Char('u') if control=>{let start=self.input[..self.cursor].rfind('\n').map_or(0,|i|i+1);self.input.drain(start..self.cursor);self.cursor=start;},
                    KeyCode::Char('j') if control=>self.insert("\n"),
                    KeyCode::Esc if self.scroll>0=>self.scroll=0,
                    KeyCode::Esc=>return Some("/stop".into()),
                    KeyCode::Char(c) if !control&&!key.modifiers.contains(KeyModifiers::SUPER)=>self.insert(&c.to_string()),
                    KeyCode::Enter if key.modifiers.intersects(KeyModifiers::ALT|KeyModifiers::SHIFT)=>self.insert("\n"),
                    KeyCode::Enter=>{
                        if self.input.trim().is_empty(){return None;}
                        let text=std::mem::take(&mut self.input);self.cursor=0;
                        if self.history.last()!=Some(&text){self.history.push(text.clone());}
                        self.history_index=self.history.len();self.draft.clear();self.scroll=0;return Some(text);
                    }
                    KeyCode::Backspace=>{let start=self.previous_boundary();self.input.drain(start..self.cursor);self.cursor=start;},
                    KeyCode::Delete=>{let end=self.next_boundary();self.input.drain(self.cursor..end);},
                    KeyCode::Left=>self.cursor=self.previous_boundary(),
                    KeyCode::Right=>self.cursor=self.next_boundary(),
                    KeyCode::Home=>self.cursor=if control {0}else{self.input[..self.cursor].rfind('\n').map_or(0,|i|i+1)},
                    KeyCode::End=>self.cursor=if control {self.input.len()}else{self.input[self.cursor..].find('\n').map_or(self.input.len(),|i|self.cursor+i)},
                    KeyCode::Up if self.history_index>0=>{
                        if self.history_index==self.history.len(){self.draft=self.input.clone();}
                        self.history_index-=1;self.input=self.history[self.history_index].clone();self.cursor=self.input.len();
                    }
                    KeyCode::Down if self.history_index<self.history.len()=>{
                        self.history_index+=1;self.input=if self.history_index==self.history.len(){self.draft.clone()}else{self.history[self.history_index].clone()};self.cursor=self.input.len();
                    }
                    KeyCode::PageUp=>self.scroll=self.scroll.saturating_add(self.height/2).min(self.body_len),
                    KeyCode::PageDown=>self.scroll=self.scroll.saturating_sub(self.height/2),
                    _=>{},
                }
            }
            _=>{},
        }
        None
    }
    fn frame(&mut self)->(Vec<Line>,(u16,u16)) {
        let width=self.width.saturating_sub(4).max(1);
        let input_width=width.saturating_sub(4).max(1);
        let input_lines=wrap(&self.input,input_width);
        let before=wrap(&self.input[..self.cursor],input_width);
        let input_rows=input_lines.len().min((self.height/4).clamp(1,6));
        let first_input=(before.len()-1).saturating_sub(input_rows-1);
        let reserved=input_rows+4;
        let rule=format!("  {}","─".repeat(width));
        let mut header=vec![String::new()];
        header.extend(brand(width,self.height));header.push(String::new());header.push(rule.clone());header.push(String::new());
        header.truncate(self.height.saturating_sub(reserved+1));
        let body_height=self.height.saturating_sub(header.len()+reserved);
        let mut body=Vec::new();
        for entry in &mut self.entries {
            let user=entry.who=="你";
            let align=|line:Line|{let padding=if user{width.saturating_sub(line.width())}else{0};line.surround(&format!("  {:padding$}",""),"")};
            body.push(align(Line::from(entry.who.as_str())));
            if width>=5 {
                let limit=if user{(width*3/4).max(5)}else{width};
                let content_width=limit-4;
                if entry.rendered.as_ref().is_none_or(|(w,_)|*w!=content_width){
                    let lines=if entry.who=="LING"{markdown::render(&entry.text,content_width)}else{rich::wrap(&Line::from(entry.text.as_str()),content_width)};
                    entry.rendered=Some((content_width,lines));
                }
                let lines=&entry.rendered.as_ref().unwrap().1;
                let inner=lines.iter().map(Line::width).max().unwrap_or(0).max(1);
                body.push(align(Line::from(format!("┌{}┐","─".repeat(inner+2)))));
                for line in lines {
                    let padding=" ".repeat(inner.saturating_sub(line.width()));
                    let text=if user{line.clone().surround(&padding,"")}else{line.clone().surround("",&padding)};
                    body.push(align(text.surround("│ "," │")));
                }
                body.push(align(Line::from(format!("└{}┘","─".repeat(inner+2)))));
            }else{
                body.extend(rich::wrap(&Line::from(entry.text.as_str()),width).into_iter().map(align));
            }
            body.push(Line::default());
        }
        if self.scroll>0 {self.scroll=self.scroll.saturating_add(body.len().saturating_sub(self.body_len));}
        self.body_len=body.len();self.scroll=self.scroll.min(body.len().saturating_sub(body_height));
        let end=body.len().saturating_sub(self.scroll);let start=end.saturating_sub(body_height);
        let mut frame:Vec<Line>=header.into_iter().map(Line::from).collect();
        frame.extend_from_slice(&body[start..end]);
        frame.resize(frame.len()+body_height-(end-start),Line::default());
        self.return_row=frame.len();
        if self.scroll>0 {
            frame.push(format!("  {} · ↓ 回到最新 · Esc",self.status).into());
        }else{frame.push(format!("  {}",self.status).into());}
        frame.push(rule.clone().into());
        let input_top=frame.len();self.input_area=(input_top,first_input,input_width);
        for (i,line) in input_lines.iter().skip(first_input).take(input_rows).enumerate(){frame.push(format!("{}{line}",if i==0{"  你 › "}else{"       "}).into());}
        while frame.len()<input_top+input_rows {frame.push(Line::default());}
        frame.push(rule.into());
        // 底部只留一行常用的，其余 /help 看
        frame.push("  /tasks 子任务   /stop 打断   /settings 设置   /exit 退出   /help 全部命令".into());
        frame.resize(self.height,Line::default());frame.truncate(self.height);
        let cursor_x=7+UnicodeWidthStr::width(before.last().unwrap().as_str());
        let cursor_y=input_top+before.len()-1-first_input;
        let cursor=(cursor_x.min(self.width.saturating_sub(1)) as u16,cursor_y.min(self.height.saturating_sub(1)) as u16);
        (frame.into_iter().map(|line|rich::clip(&line,self.width.saturating_sub(1))).collect(),cursor)
    }
    pub fn draw(&mut self)->Result<()> {
        if !self.dirty {return Ok(());}
        if self.resized {
            // 拖动窗口时大小事件一串一串来，最后以终端现在的大小为准
            self.resized=false;
            if self.active&&let Ok((w,h))=terminal::size(){self.width=usize::from(w);self.height=usize::from(h);}
            if self.active {queue!(io::stdout(),ResetColor,Clear(ClearType::All))?;}
        }
        let (frame,cursor)=match self.tasks.as_mut() {Some(view)=>view.frame(self.width,self.height),None=>{let (f,c)=self.frame();(f,Some(c))}};
        let mut out=io::stdout();
        queue!(out,Hide,ResetColor)?;
        for (row,line) in frame.iter().enumerate() {
            if self.previous.get(row)!=Some(line){
                queue!(out,MoveTo(0,row as u16),SetAttribute(Attribute::Reset),ResetColor,Clear(ClearType::CurrentLine))?;
                for span in &line.0{queue!(out,SetAttribute(Attribute::Reset),ResetColor,SetStyle(span.style),Print(&span.text))?;}
                queue!(out,SetAttribute(Attribute::Reset),ResetColor)?;
            }
        }
        match cursor {Some(c)=>queue!(out,MoveTo(c.0,c.1),Show)?,None=>queue!(out,Hide)?}
        out.flush()?;
        self.previous=frame;self.dirty=false;Ok(())
    }
}
impl Drop for Screen {
    fn drop(&mut self) {if self.active {let mut out=io::stdout();let _=execute!(out,DisableMouseCapture,DisableBracketedPaste,ResetColor,Show);let _=out.write_all(b"\x1b[?1007l");let _=execute!(out,LeaveAlternateScreen);let _=terminal::disable_raw_mode();}}
}
/// 输入框里每个字的位置（字节、第几行、第几列），和 wrap 的折行一致；最后一项是末尾
fn positions(text:&str,width:usize)->Vec<(usize,usize,usize)> {
    let width=width.max(1);let (mut out,mut line,mut column)=(Vec::new(),0,0);
    for (i,grapheme) in text.grapheme_indices(true) {
        if matches!(grapheme,"\n"|"\r\n"){out.push((i,line,column));line+=1;column=0;continue;}
        if grapheme!="\t"&&grapheme.chars().any(char::is_control){continue;}
        let cost=if grapheme=="\t"{4}else{UnicodeWidthStr::width(grapheme)};let cost=if cost>width{1}else{cost};
        if column+cost>width {line+=1;column=0;}
        out.push((i,line,column));column+=cost;
    }
    out.push((text.len(),line,column));out
}
fn wrap(text:&str,width:usize)->Vec<String> {
    let width=width.max(1);let text=text.replace('\t',"    ");let mut result=Vec::new();let mut line=String::new();let mut columns=0;
    for grapheme in text.graphemes(true) {
        if matches!(grapheme,"\n"|"\r\n"){result.push(std::mem::take(&mut line));columns=0;continue;}
        if grapheme.chars().any(char::is_control){continue;}
        let cost=UnicodeWidthStr::width(grapheme);let (grapheme,cost)=if cost>width {("?",1)}else{(grapheme,cost)};
        if columns+cost>width {result.push(std::mem::take(&mut line));columns=0;}
        line.push_str(grapheme);columns+=cost;
    }
    result.push(line);result
}
fn raster(source:&str,scale:usize)->Vec<String> {
    let rows:Vec<_>=source.lines().map(str::as_bytes).collect();
    let width=rows[0].len()*scale;let height=rows.len()*scale;
    let on=|x:usize,y:usize| rows[y/scale][x/scale]==b'#';
    (0..height).step_by(2).map(|y|(0..width).map(|x|match(on(x,y),y+1<height&&on(x,y+1)){(true,true)=>'█',(true,false)=>'▀',(false,true)=>'▄',_=>' '}).collect()).collect()
}
/// 点阵 LING（不带左边距），引导页居中用
pub fn logo()->Vec<String> { raster(include_str!("brand/ling.txt"), 1) }
fn brand(width:usize,height:usize)->Vec<String> {
    if width < 33 || height < 12 { return vec!["  LING".into()]; }
    raster(include_str!("brand/ling.txt"), 1).into_iter().map(|line| format!("  {line}")).collect()
}
pub fn task(task:&Value)->String {
    let state=task["state"].as_str().unwrap_or_default();
    let mark=match state {"done"=>"✓","failed"|"timeout"|"interrupted"=>"!","cancelled"=>"×",_=>"·"};
    let label=match state {"queued"=>"排队","running"=>"进行中","waiting_user"=>"等待回答","done"=>"已完成","failed"=>"失败","cancelled"=>"已取消","timeout"=>"超时","interrupted"=>"被打断",_=>"未知"};
    let mut text=format!("{mark} {}  {}\n  {label}",task["id"].as_str().unwrap_or_default(),task["title"].as_str().unwrap_or_default());
    // 完成 / 失败的不再显示最后那条「正在…」（旧记录里还留着）
    if let Some(activity)=task["activity"].as_str().filter(|s|!s.is_empty()&&!matches!(task["state"].as_str(),Some("done"|"failed"|"timeout"))) {text.push_str(&format!(" · {activity}"));}
    text
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edit_in_the_middle_by_word_keys_and_mouse() {
        use crossterm::event::{KeyEvent,MouseEvent};
        let key=|code,modifiers|Event::Key(KeyEvent::new(code,modifiers));
        let mut screen=Screen::new(80,24);screen.insert("hello big world");
        screen.input(key(KeyCode::Left,KeyModifiers::ALT));assert_eq!(&screen.input[screen.cursor..],"world");
        screen.input(key(KeyCode::Backspace,KeyModifiers::ALT));assert_eq!(screen.input,"hello world");
        screen.input(key(KeyCode::Char('b'),KeyModifiers::ALT));assert_eq!(screen.cursor,0);assert_eq!(screen.input,"hello world"); // Alt+b 不再打出 b
        screen.input(key(KeyCode::Char('f'),KeyModifiers::ALT));assert_eq!(screen.cursor,5);
        screen.input(key(KeyCode::Char('k'),KeyModifiers::CONTROL));assert_eq!(screen.input,"hello");
        // 鼠标点输入框：「  你 › 」占 7 列，「你好」各 2 列，点第 9 列落在「好」前面
        screen.input(key(KeyCode::Char('u'),KeyModifiers::CONTROL));screen.insert("你好世界");screen.frame();
        let (top,_,_)=screen.input_area;
        screen.input(Event::Mouse(MouseEvent{kind:MouseEventKind::Down(MouseButton::Left),column:9,row:top as u16,modifiers:KeyModifiers::NONE}));
        screen.input(key(KeyCode::Backspace,KeyModifiers::NONE));assert_eq!(screen.input,"好世界");
    }
    #[test]
    fn finished_task_hides_its_last_activity() {
        let t=|state:&str|task(&serde_json::json!({"id":"t1","title":"查","state":state,"activity":"正在用 shell：ls"}));
        assert!(t("running").contains("正在用 shell"));assert!(!t("done").contains("正在"));assert!(!t("failed").contains("正在"));
    }
    #[test]
    fn failed_reply_stays_visible_and_chat_is_bounded() {
        let mut screen=Screen::new(80,24);screen.start_reply();screen.delta("写到一半");screen.fail_reply("网络失败");screen.finish_reply("网络失败");
        assert!(screen.entries.iter().any(|e|e.who=="错误"&&e.text=="网络失败"));assert!(screen.entries.iter().any(|e|e.text.contains("写到一半")&&e.text.contains("未完成")));assert!(screen.status.contains("未完成"));
        for i in 0..110{screen.add(if i%2==0{"你"}else{"LING"},&i.to_string());}
        let chat:Vec<_>=screen.entries.iter().filter(|e|matches!(e.who.as_str(),"你"|"LING")).collect();assert_eq!(chat.len(),100);assert_eq!(chat[0].text,"10");
        screen.restore_draft("未发送🙂");screen.load_history(vec![]);assert_eq!(screen.draft_text(),"未发送🙂");
        screen.start_reply();screen.delta("重连后只收到末尾");screen.finish_reply("完整回复");assert_eq!(screen.entries.last().unwrap().text,"完整回复");
    }
    #[test]
    fn fullscreen_layout_fits_resizes_and_chinese() {
        for (w,h) in [(174,55),(80,24),(32,12),(10,5),(1,1)] {
            let mut screen=Screen::new(w,h);screen.add("LING",&"中文与 English mixed\n".repeat(30));screen.insert(&"长输入🙂\n".repeat(8));
            let (frame,cursor)=screen.frame();assert_eq!(frame.len(),h);
            assert!(frame.iter().all(|s|s.width()<w));assert!(usize::from(cursor.0)<w&&usize::from(cursor.1)<h);
        }
    }
    #[test]
    fn fullscreen_editing_keeps_chinese_graphemes_and_draft() {
        use crossterm::event::KeyEvent;
        let key=|code|Event::Key(KeyEvent::new(code,KeyModifiers::NONE));
        let mut screen=Screen::new(80,24);screen.input(Event::Paste("中文👨‍👩‍👧\r\n下一行".into()));
        assert_eq!(screen.input(key(KeyCode::Enter)).unwrap(),"中文👨‍👩‍👧\n下一行");
        screen.insert("草稿");screen.input(key(KeyCode::Up));screen.input(key(KeyCode::Down));assert_eq!(screen.input,"草稿");
        screen.input(key(KeyCode::Backspace));assert_eq!(screen.input,"草");
        screen.insert("👨‍👩‍👧");screen.input(key(KeyCode::Backspace));assert_eq!(screen.input,"草");
    }
    #[test]
    fn ling_mouse_scroll_keeps_input_and_stays_in_transcript() {
        use crossterm::event::{MouseEvent,KeyEvent};
        let mut screen=Screen::new(80,24);screen.add("LING",&"聊天记录\n".repeat(80));screen.insert("未发送草稿");screen.frame();
        let mouse=|kind|Event::Mouse(MouseEvent{kind,column:10,row:4,modifiers:KeyModifiers::NONE});
        assert!(screen.input(mouse(MouseEventKind::ScrollUp)).is_none());screen.frame();assert!(screen.scroll>0);assert_eq!(screen.input,"未发送草稿");
        for _ in 0..100 {screen.input(mouse(MouseEventKind::ScrollUp));screen.frame();}
        assert!(screen.scroll<=screen.body_len);
        screen.input(Event::Key(KeyEvent::new(KeyCode::Esc,KeyModifiers::NONE)));assert_eq!(screen.scroll,0);assert_eq!(screen.input,"未发送草稿");
    }
}
