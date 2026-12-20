use crossterm::style::ContentStyle;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line(pub Vec<Span>);
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span { pub text:String, pub style:ContentStyle }

pub fn display_width(text:&str)->usize {UnicodeWidthStr::width(text)}
impl From<String> for Line {fn from(text:String)->Self {let mut line=Self::default();line.push(&text,ContentStyle::default());line}}
impl From<&str> for Line {fn from(text:&str)->Self {text.to_owned().into()}}
impl Line {
    pub fn push(&mut self,text:&str,style:ContentStyle) {
        let text:String=text.chars().filter(|c|!c.is_control()||matches!(c,'\n'|'\t')).collect();
        if text.is_empty(){return;}
        if let Some(last)=self.0.last_mut().filter(|s|s.style==style){last.text.push_str(&text);}
        else{self.0.push(Span{text,style});}
    }
    pub fn styled(text:&str,style:ContentStyle)->Self {let mut line=Self::default();line.push(text,style);line}
    pub fn text(&self)->String {self.0.iter().map(|s|s.text.as_str()).collect()}
    pub fn width(&self)->usize {display_width(&self.text())}
    pub fn append(&mut self,line:Self){for span in line.0{self.push(&span.text,span.style);}}
    pub fn surround(self,prefix:&str,suffix:&str)->Self {
        let mut line=Self::from(prefix);line.append(self);line.push(suffix,ContentStyle::default());line
    }
}

pub fn wrap(line:&Line,width:usize)->Vec<Line> {
    let width=width.max(1);let mut rows=Vec::new();let mut current=Line::default();let mut columns=0;
    for span in &line.0 {
        for grapheme in span.text.graphemes(true) {
            if matches!(grapheme,"\n"|"\r\n"){rows.push(std::mem::take(&mut current));columns=0;continue;}
            let grapheme=if grapheme=="\t"{"    "}else{grapheme};
            for part in grapheme.graphemes(true) {
                let cost=display_width(part);let (part,cost)=if cost>width{("?",1)}else{(part,cost)};
                if columns+cost>width{rows.push(std::mem::take(&mut current));columns=0;}
                current.push(part,span.style);columns+=cost;
            }
        }
    }
    rows.push(current);rows
}

pub fn clip(line:&Line,width:usize)->Line {
    if width==0{Line::default()}else{wrap(line,width).into_iter().next().unwrap_or_default()}
}
