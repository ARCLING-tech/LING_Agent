use crate::rich::{self,Line,display_width};
use crossterm::style::{Attribute,Color,ContentStyle};
use pulldown_cmark::{Alignment,CodeBlockKind,Event,HeadingLevel,Options,Parser,Tag,TagEnd};
use std::sync::LazyLock;
use syntect::{easy::HighlightLines,highlighting::{FontStyle,ThemeSet},parsing::SyntaxSet};

mod math;

pub fn render(source:&str,width:usize)->Vec<Line> {
    let width=width.max(1);
    let options=Options::ENABLE_STRIKETHROUGH|Options::ENABLE_TABLES|Options::ENABLE_TASKLISTS;
    let math=math::MathMarkdown::new(source,options,Some(width+4));
    let mut writer=Writer::new(width);
    for (event,range) in math.events(Parser::new_ext(&math.markdown,options).into_offset_iter()) {
        let display=math.display_ranges.iter().any(|r|r.start<=range.start&&range.end<=r.end);
        writer.event(event,display);
    }
    // Unclosed formula delimiters stay visible while the reply is streaming.
    if math.pending_start.is_some(){writer.flush();}
    writer.flush();
    while writer.rows.last().is_some_and(|line|line.0.is_empty()){writer.rows.pop();}
    if writer.rows.is_empty(){writer.rows.push(Line::default());}
    writer.rows
}

fn colored(color:Color)->ContentStyle {ContentStyle{foreground_color:Some(color),..ContentStyle::default()}}

struct List { next:Option<u64> }
#[derive(Default)]
struct Table { rows:Vec<Vec<Line>>, current:Vec<Line>, align:Vec<Alignment>, cell:Line }
struct Writer {
    width:usize,rows:Vec<Line>,line:Line,style:ContentStyle,styles:Vec<ContentStyle>,
    lists:Vec<List>,quotes:usize,item_marker:Option<String>,links:Vec<String>,
    code:Option<(String,String)>,table:Option<Table>,
}
impl Writer {
    fn new(width:usize)->Self {Self{width,rows:Vec::new(),line:Line::default(),style:ContentStyle::default(),styles:Vec::new(),lists:Vec::new(),quotes:0,item_marker:None,links:Vec::new(),code:None,table:None}}
    fn push(&mut self,text:&str) {
        if let Some(table)=&mut self.table{table.cell.push(text,self.style);}
        else{self.line.push(text,self.style);}
    }
    fn flush(&mut self) {
        if self.line.0.is_empty(){return;}
        let quote="│ ".repeat(self.quotes);let indent="  ".repeat(self.lists.len().saturating_sub(1));
        let marker=self.item_marker.take().unwrap_or_else(||if self.lists.is_empty(){String::new()}else{"  ".into()});
        let prefix=format!("{quote}{indent}{marker}");let prefix_width=display_width(&prefix).min(self.width.saturating_sub(1));
        let rows=rich::wrap(&self.line,self.width.saturating_sub(prefix_width));
        for (i,row) in rows.into_iter().enumerate() {
            let prefix=if i==0{rich::clip(&Line::from(prefix.as_str()),prefix_width)}else{Line::from(format!("{quote}{indent}{}"," ".repeat(display_width(&marker))))};
            let mut line=prefix;line.append(row);self.rows.push(rich::clip(&line,self.width));
        }
        self.line=Line::default();
    }
    fn gap(&mut self) {self.flush();if self.rows.last().is_some_and(|r|!r.0.is_empty()){self.rows.push(Line::default());}}
    fn enter_style(&mut self,attribute:Attribute){self.styles.push(self.style);self.style.attributes.set(attribute);}
    fn leave_style(&mut self){self.style=self.styles.pop().unwrap_or_default();}
    fn event(&mut self,event:Event<'_>,display:bool) {
        if let Some((_,text))=&mut self.code {
            if let Event::End(TagEnd::CodeBlock)=event {
                let (language,text)=self.code.take().unwrap();self.code_lines(&language,&text);self.gap();
            }else if let Event::Text(content)=event{text.push_str(&content);}
            return;
        }
        match event {
            Event::Start(tag)=>match tag {
                Tag::Paragraph=>self.flush(),
                Tag::Heading{level,..}=>{self.gap();self.styles.push(self.style);self.style.attributes.set(match level{HeadingLevel::H1|HeadingLevel::H2|HeadingLevel::H3=>Attribute::Bold,_=>Attribute::Italic});if level==HeadingLevel::H1{self.style.attributes.set(Attribute::Underlined);}if level==HeadingLevel::H3{self.style.attributes.set(Attribute::Italic);}},
                Tag::Strong=>self.enter_style(Attribute::Bold),Tag::Emphasis=>self.enter_style(Attribute::Italic),Tag::Strikethrough=>self.enter_style(Attribute::CrossedOut),
                Tag::BlockQuote(_)=>{self.gap();self.quotes+=1;},
                Tag::List(start)=>{self.flush();self.lists.push(List{next:start});},
                Tag::Item=>{self.flush();if let Some(list)=self.lists.last_mut(){self.item_marker=Some(if let Some(number)=&mut list.next{let marker=format!("{number}. ");*number=number.saturating_add(1);marker}else{"• ".into()});}},
                Tag::CodeBlock(kind)=>{self.gap();self.code=Some((match kind{CodeBlockKind::Fenced(lang)=>lang.split_whitespace().next().unwrap_or_default().to_owned(),CodeBlockKind::Indented=>String::new()},String::new()));},
                Tag::Link{dest_url,..}|Tag::Image{dest_url,..}=>{self.links.push(dest_url.to_string());self.enter_style(Attribute::Underlined);},
                Tag::Table(align)=>{self.gap();self.table=Some(Table{align,..Table::default()});},
                Tag::TableCell=>{if let Some(t)=&mut self.table{t.cell=Line::default();}},
                _=>{},
            },
            Event::End(tag)=>match tag {
                TagEnd::Paragraph=>self.gap(),TagEnd::Heading(_)=>{self.flush();self.leave_style();self.gap();},
                TagEnd::Strong|TagEnd::Emphasis|TagEnd::Strikethrough=>self.leave_style(),
                TagEnd::BlockQuote(_)=>{self.flush();self.quotes=self.quotes.saturating_sub(1);self.gap();},
                TagEnd::Item=>self.flush(),TagEnd::List(_)=>{self.flush();self.lists.pop();self.gap();},
                TagEnd::Link|TagEnd::Image=>{self.leave_style();if let Some(url)=self.links.pop().filter(|s|!s.is_empty()&&s!=&self.line.text()){self.push(&format!(" ({url})"));}},
                TagEnd::TableCell=>{if let Some(t)=&mut self.table{t.current.push(std::mem::take(&mut t.cell));}},
                TagEnd::TableHead|TagEnd::TableRow=>{if let Some(t)=&mut self.table{t.rows.push(std::mem::take(&mut t.current));}},
                TagEnd::Table=>{if let Some(table)=self.table.take(){self.table_lines(table);}self.gap();},
                _=>{},
            },
            Event::Text(text)=>{if display&&self.table.is_none(){self.flush();for line in text.lines(){self.push(line);self.flush();}}else{self.push(&text);}},
            Event::Code(text)=>{let old=self.style;self.style.foreground_color=Some(Color::Cyan);self.push(&text);self.style=old;},
            Event::SoftBreak=>self.push(" "),Event::HardBreak=>{if self.table.is_some(){self.push(" / ");}else{self.flush();}},
            Event::Rule=>{self.gap();self.push(&"─".repeat(self.width));self.gap();},
            Event::TaskListMarker(checked)=>{self.item_marker=None;self.push(if checked{"☑ "}else{"☐ "});},
            Event::Html(text)|Event::InlineHtml(text)=>self.push(&text),
            Event::FootnoteReference(text)=>self.push(&format!("[{text}]")),
            Event::InlineMath(text)|Event::DisplayMath(text)=>self.push(&text),
        }
    }
    fn code_lines(&mut self,language:&str,text:&str) {
        static SYNTAX:LazyLock<SyntaxSet>=LazyLock::new(SyntaxSet::load_defaults_newlines);
        static THEMES:LazyLock<ThemeSet>=LazyLock::new(ThemeSet::load_defaults);
        let syntax=SYNTAX.find_syntax_by_token(language).unwrap_or_else(||SYNTAX.find_syntax_plain_text());
        let theme=&THEMES.themes["base16-ocean.dark"];let mut highlighter=HighlightLines::new(syntax,theme);
        if !language.is_empty(){self.line.push(language,colored(Color::DarkCyan));self.flush();}
        for source in text.split_inclusive('\n') {
            match highlighter.highlight_line(source,&SYNTAX) {
                Ok(parts)=>for (style,text) in parts {
                    let mut terminal=ContentStyle::default();
                    if Some(style.foreground)!=theme.settings.foreground {terminal.foreground_color=Some(Color::Rgb{r:style.foreground.r,g:style.foreground.g,b:style.foreground.b});}
                    if style.font_style.contains(FontStyle::BOLD){terminal.attributes.set(Attribute::Bold);}
                    if style.font_style.contains(FontStyle::ITALIC){terminal.attributes.set(Attribute::Italic);}
                    self.line.push(text.trim_end_matches('\n'),terminal);
                },
                Err(_)=>self.line.push(source.trim_end_matches('\n'),ContentStyle::default()),
            }
            if self.line.0.is_empty(){self.rows.push(Line::default());}else{self.flush();}
        }
    }
    fn table_lines(&mut self,table:Table) {
        let count=table.rows.iter().map(Vec::len).max().unwrap_or(0);if count==0{return;}
        let mut widths=vec![1;count];
        for row in &table.rows{for (i,cell) in row.iter().enumerate(){widths[i]=widths[i].max(cell.width());}}
        if self.width<count.saturating_mul(5).saturating_sub(3) {
            let headers=&table.rows[0];
            for row in table.rows.iter().skip(1){for (i,cell) in row.iter().enumerate(){let mut line=headers.get(i).cloned().unwrap_or_default();line.push(": ",ContentStyle::default());line.append(cell.clone());self.line=line;self.flush();}self.gap();}
            return;
        }
        let available=self.width.saturating_sub((count-1)*3);
        while widths.iter().sum::<usize>()>available {
            let i=(0..count).max_by_key(|i|widths[*i]).unwrap();if widths[i]<=1{break;}widths[i]-=1;
        }
        for (row_index,row) in table.rows.iter().enumerate() {
            let cells:Vec<_>=(0..count).map(|i|rich::wrap(row.get(i).unwrap_or(&Line::default()),widths[i])).collect();
            let height=cells.iter().map(Vec::len).max().unwrap_or(1);
            for y in 0..height {
                let mut line=Line::default();
                for i in 0..count {
                    if i>0{line.push(" │ ",ContentStyle::default());}
                    let mut cell=cells[i].get(y).cloned().unwrap_or_default();
                    if row_index==0{for span in &mut cell.0{span.style.attributes.set(Attribute::Bold);}}
                    let padding=widths[i].saturating_sub(cell.width());
                    let left=match table.align.get(i){Some(Alignment::Right)=>padding,Some(Alignment::Center)=>padding/2,_=>0};
                    line.push(&" ".repeat(left),ContentStyle::default());line.append(cell);line.push(&" ".repeat(padding-left),ContentStyle::default());
                }
                self.line=line;self.flush();
            }
            if row_index==0 {self.line=Line::from(widths.iter().map(|w|"─".repeat(*w)).collect::<Vec<_>>().join("─┼─"));self.flush();}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn markdown_styles_code_tables_and_width() {
        let source="# 标题\n\n**加粗**、*斜体*与 `code`\n\n- [x] 完成\n- 未完成\n\n> 引用\n\n```rust\nfn main() { println!(\"hello\"); }\n```\n\n| 项目 | 值 |\n| --- | ---: |\n| 电压 | 12 V |";
        for width in [1,12,40,100] {
            let lines=render(source,width);assert!(lines.iter().all(|l|l.width()<=width));
            let plain=lines.iter().map(Line::text).collect::<Vec<_>>().join("\n");assert!(!plain.contains("**"));assert!(!plain.contains("```"));
            assert!(lines.iter().flat_map(|l|&l.0).any(|s|s.style.attributes.has(Attribute::Bold)));
        }
    }
    #[test]
    fn codex_math_protects_source_and_spatial_layout() {
        let text=render(r"$x^2 + \alpha$ and `\(x^2\)`; $\unsupported{x}$; cost $20 and $30.",80).iter().map(Line::text).collect::<Vec<_>>().join("\n");
        assert!(text.contains("x² + α"));assert!(text.contains(r"\(x^2\)"));assert!(text.contains(r"$\unsupported{x}$"));assert!(text.contains("$20 and $30"));
        let fraction=render("$$\n\\frac{1}{2}\n$$",40).iter().map(Line::text).collect::<Vec<_>>().join("\n");assert!(fraction.contains('─'));assert!(!fraction.contains("frac"));
        let matrix=render("$$\n\\begin{pmatrix}a & b \\\\ c & d\\end{pmatrix}\n$$",40);assert!(matrix.len()>=2);
        assert!(render("**hi\x1b[2J**",20).iter().all(|l|!l.text().contains('\x1b')));
    }
}
