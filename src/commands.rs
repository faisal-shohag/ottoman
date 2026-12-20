//! The executor's command language (structured tools build these; text lines remain for tests/benchmarks): one command per line, e.g. `click #12`, `type #4 "hello" enter`,
//! `press Control+S`, `open "Notepad"`. Refs (`#N`) come from the latest view; `X Y` points are on the 0-1000 grid
//! of the latest screenshot.

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Ref(usize),
    Point(f64, f64),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Shot {
    Page,
    FullPage,
    Element(usize),
    Desktop,
    Window(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cmd {
    Click {
        target: Target,
        right: bool,
        double: bool,
    },
    Hover(Target),
    Drag {
        from: Target,
        to: Target,
    },
    DragBy {
        from: usize,
        dx: f64,
        dy: f64,
    },
    /// `direction` None with a ref: scroll that element into view.
    Scroll {
        target: Option<Target>,
        up: Option<bool>,
    },
    Type {
        r: usize,
        text: String,
        append: bool,
        enter: bool,
    },
    Select {
        r: usize,
        values: Vec<String>,
    },
    Press(String),
    Open(String),
    Focus(String),
    Minimize(String),
    Maximize(String),
    Close(String),
    Browser(Option<String>),
    Navigate(String),
    Back,
    Tabs,
    Tab(usize),
    NewTab(String),
    CloseTab(usize),
    Dialog {
        accept: bool,
        text: Option<String>,
    },
    Upload {
        r: usize,
        file: String,
    },
    Paste {
        r: usize,
        file: Option<String>,
    },
    Read,
    Look,
    Screenshot {
        what: Shot,
        copy: bool,
        name: Option<String>,
    },
    Saved,
    Wait {
        ms: Option<u64>,
        text: Option<String>,
    },
    /// `confirm_action "summary"`: ask the user before an irreversible action; a yes covers the next one.
    Confirm(String),
    Say(String),
    Ask(String),
    Done(String),
}

impl Cmd {
    /// Commands that only look, so they never reset the "failed twice" memory.
    pub fn is_look(&self) -> bool {
        matches!(self, Cmd::Read | Cmd::Look | Cmd::Tabs | Cmd::Saved | Cmd::Wait { .. })
    }
}

/// Splits a line into words, keeping "quoted strings" (with \" \\ \n escapes) as one word.
fn words(line: &str) -> Result<Vec<(String, bool)>, String> {
    let mut out = vec![];
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '"' {
            chars.next();
            let mut s = String::new();
            loop {
                match chars.next() {
                    None => return Err("Unclosed quote.".into()),
                    Some('"') => break,
                    Some('\\') => match chars.next() {
                        Some('n') => s.push('\n'),
                        Some('t') => s.push('\t'),
                        Some(o) => s.push(o),
                        None => return Err("Unclosed quote.".into()),
                    },
                    Some(o) => s.push(o),
                }
            }
            out.push((s, true));
        } else {
            let mut s = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                s.push(c);
                chars.next();
            }
            out.push((s, false));
        }
    }
    Ok(out)
}

struct Args {
    w: Vec<(String, bool)>,
    i: usize,
    line: String,
}

impl Args {
    fn err<T>(&self, why: &str) -> Result<T, String> {
        Err(format!("Cannot run `{}`: {why}", self.line))
    }
    fn peek(&self) -> Option<&(String, bool)> {
        self.w.get(self.i)
    }
    fn next(&mut self) -> Option<(String, bool)> {
        let v = self.w.get(self.i).cloned();
        self.i += 1;
        v
    }
    fn reff(&mut self) -> Result<usize, String> {
        match self.next() {
            Some((s, false)) if s.starts_with('#') => s[1..].parse().or_else(|_| self.err("bad ref")),
            _ => self.err("expected a ref like #12"),
        }
    }
    fn is_ref(&self) -> bool {
        self.peek().is_some_and(|(s, q)| !q && s.starts_with('#'))
    }
    fn num(&mut self) -> Result<f64, String> {
        match self.next() {
            Some((s, false)) => s.parse().or_else(|_| self.err("expected a number")),
            _ => self.err("expected a number"),
        }
    }
    fn is_num(&self) -> bool {
        self.peek().is_some_and(|(s, q)| !q && s.parse::<f64>().is_ok())
    }
    fn target(&mut self) -> Result<Target, String> {
        if self.is_ref() { Ok(Target::Ref(self.reff()?)) } else { Ok(Target::Point(self.num()?, self.num()?)) }
    }
    fn text(&mut self) -> Result<String, String> {
        match self.next() {
            Some((s, true)) => Ok(s),
            _ => self.err("expected a \"quoted\" text"),
        }
    }
    fn opt_text(&mut self) -> Option<String> {
        if self.peek().is_some_and(|(_, q)| *q) { self.next().map(|w| w.0) } else { None }
    }
    /// Remaining bare words, lowercased (flags like `right`, `enter`).
    fn flags(&mut self) -> Result<Vec<String>, String> {
        let mut f = vec![];
        while let Some((s, q)) = self.next() {
            if q {
                return self.err(&format!("unexpected \"{s}\""));
            }
            f.push(s.to_lowercase());
        }
        Ok(f)
    }
    fn only(&mut self, allowed: &[&str]) -> Result<Vec<String>, String> {
        let f = self.flags()?;
        if let Some(bad) = f.iter().find(|x| !allowed.contains(&x.as_str())) {
            return self.err(&format!("unknown option {bad}"));
        }
        Ok(f)
    }
    fn end(&mut self) -> Result<(), String> {
        self.only(&[]).map(|_| ())
    }
}

/// Parses one line; None for blank lines, comments (`//`, `#` followed by a space) and prose the model added.
pub fn parse(line: &str) -> Option<Result<Cmd, String>> {
    let line = line.trim().trim_start_matches(['-', '*']).trim();
    if line.is_empty() || line.starts_with("//") || line.starts_with("# ") || line.starts_with("```") {
        return None;
    }
    let line = line.trim_matches('`').trim();
    let w = match words(line) {
        Ok(w) => w,
        Err(e) => return Some(Err(format!("Cannot run `{line}`: {e}"))),
    };
    let verb = w[0].0.to_lowercase();
    let mut a = Args { w, i: 1, line: line.into() };
    Some(parse_verb(&verb, &mut a))
}

fn parse_verb(verb: &str, a: &mut Args) -> Result<Cmd, String> {
    let c = match verb {
        "click" | "double" | "rightclick" => {
            let target = a.target()?;
            let f = a.only(&["right", "double", "left"])?;
            Cmd::Click { target, right: verb == "rightclick" || f.contains(&"right".into()), double: verb == "double" || f.contains(&"double".into()) }
        }
        "hover" => {
            let t = a.target()?;
            a.end()?;
            Cmd::Hover(t)
        }
        "drag" => {
            if a.is_ref() {
                let from = a.reff()?;
                if a.peek().is_some_and(|w| w.0.eq_ignore_ascii_case("by")) {
                    a.next();
                    let (dx, dy) = (a.num()?, a.num()?);
                    a.end()?;
                    return Ok(Cmd::DragBy { from, dx, dy });
                }
                let to = a.target()?;
                a.end()?;
                Cmd::Drag { from: Target::Ref(from), to }
            } else {
                let from = Target::Point(a.num()?, a.num()?);
                let to = a.target()?;
                a.end()?;
                Cmd::Drag { from, to }
            }
        }
        "scroll" => {
            let target = if a.is_ref() || a.is_num() { Some(a.target()?) } else { None };
            let f = a.only(&["up", "down"])?;
            let up = f.first().map(|d| d == "up");
            if target.is_none() && up.is_none() {
                return a.err("say up or down");
            }
            Cmd::Scroll { target, up }
        }
        "type" => {
            let r = a.reff()?;
            let text = a.text()?;
            if text.chars().count() > 2000 {
                return a.err("text longer than 2000 characters; split it");
            }
            let f = a.only(&["append", "enter", "submit", "clear"])?;
            Cmd::Type { r, text, append: f.contains(&"append".into()), enter: f.iter().any(|x| x == "enter" || x == "submit") }
        }
        "select" => {
            let r = a.reff()?;
            let mut values = vec![];
            while let Some(v) = a.opt_text() {
                values.push(v);
            }
            a.end()?;
            if values.is_empty() {
                return a.err("give at least one \"option\"");
            }
            Cmd::Select { r, values }
        }
        "press" | "key" => {
            let k = match a.next() {
                Some((k, _)) => k,
                None => return a.err("which key?"),
            };
            a.end()?;
            Cmd::Press(k)
        }
        "open" | "focus" | "minimize" | "minimise" | "maximize" | "maximise" | "close" | "navigate" | "goto" | "newtab" | "say" | "ask" | "done"
        | "confirm_action" | "confirm" => {
            // One quoted text, or (models often skip the quotes) the rest of the line as written.
            let t = if a.peek().is_some_and(|(_, q)| *q) {
                let t = a.text()?;
                a.end()?;
                t
            } else {
                a.w.drain(a.i..).map(|(s, _)| s).collect::<Vec<_>>().join(" ")
            };
            if t.is_empty() && verb != "done" {
                return a.err("expected a \"quoted\" text");
            }
            match verb {
                "open" => Cmd::Open(t),
                "focus" => Cmd::Focus(t),
                "minimize" | "minimise" => Cmd::Minimize(t),
                "maximize" | "maximise" => Cmd::Maximize(t),
                "close" => Cmd::Close(t),
                "navigate" | "goto" => Cmd::Navigate(t),
                "newtab" => Cmd::NewTab(t),
                "say" => Cmd::Say(t),
                "ask" => Cmd::Ask(t),
                "confirm_action" | "confirm" => Cmd::Confirm(t),
                _ => Cmd::Done(t),
            }
        }
        "browser" => {
            let p = a.opt_text();
            a.end()?;
            Cmd::Browser(p)
        }
        "back" => {
            a.end()?;
            Cmd::Back
        }
        "tabs" => {
            a.end()?;
            Cmd::Tabs
        }
        "read" => {
            a.end()?;
            Cmd::Read
        }
        "look" | "snapshot" => {
            a.end()?;
            Cmd::Look
        }
        "saved" => {
            a.end()?;
            Cmd::Saved
        }
        "tab" | "closetab" => {
            let n = a.num()?;
            a.end()?;
            if n < 0.0 || n.fract() != 0.0 {
                return a.err("tab index must be a whole number");
            }
            if verb == "tab" { Cmd::Tab(n as usize) } else { Cmd::CloseTab(n as usize) }
        }
        "dialog" => {
            let accept = match a.next().map(|w| w.0.to_lowercase()) {
                Some(w) if w == "accept" => true,
                Some(w) if w == "dismiss" => false,
                _ => return a.err("say accept or dismiss"),
            };
            let text = a.opt_text();
            a.end()?;
            Cmd::Dialog { accept, text }
        }
        "upload" => {
            let r = a.reff()?;
            let file = a.text()?;
            a.end()?;
            Cmd::Upload { r, file }
        }
        "paste" => {
            let r = a.reff()?;
            let file = a.opt_text();
            a.end()?;
            Cmd::Paste { r, file }
        }
        "screenshot" => {
            let what = match a.next().map(|w| w.0.to_lowercase()).as_deref() {
                Some("page") => Shot::Page,
                Some("full_page") | Some("fullpage") => Shot::FullPage,
                Some("element") => Shot::Element(a.reff()?),
                Some("desktop") | Some("screen") => Shot::Desktop,
                Some("window") => Shot::Window(a.text()?),
                _ => return a.err("say page, full_page, element #N, desktop or window \"name\""),
            };
            let mut copy = false;
            let mut name = None;
            while let Some((w, q)) = a.next() {
                match (w.to_lowercase().as_str(), q) {
                    ("copy", false) => copy = true,
                    ("name", false) => name = Some(a.text()?),
                    _ => return a.err(&format!("unknown option {w}")),
                }
            }
            Cmd::Screenshot { what, copy, name }
        }
        "wait" => {
            if let Some(t) = a.opt_text() {
                a.end()?;
                Cmd::Wait { ms: None, text: Some(t) }
            } else {
                let ms = a.num()?;
                a.end()?;
                Cmd::Wait { ms: Some(ms.clamp(0.0, 10_000.0) as u64), text: None }
            }
        }
        other => return a.err(&format!("unknown command \"{other}\"")),
    };
    Ok(c)
}

/// Splits streamed text into complete lines as they arrive.
#[derive(Default)]
pub struct LineBuf(String);

impl LineBuf {
    pub fn push(&mut self, chunk: &str) -> Vec<String> {
        self.0.push_str(chunk);
        let mut out = vec![];
        while let Some(i) = self.0.find('\n') {
            out.push(self.0[..i].to_string());
            self.0.drain(..=i);
        }
        out
    }
    pub fn finish(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.0);
        (!rest.trim().is_empty()).then_some(rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Cmd {
        parse(s).unwrap().unwrap()
    }

    #[test]
    fn unquoted_text_takes_the_rest_of_the_line() {
        assert_eq!(p("navigate http://localhost:5555/forms.html"), Cmd::Navigate("http://localhost:5555/forms.html".into()));
        assert_eq!(p("say all done now"), Cmd::Say("all done now".into()));
        assert_eq!(p("done"), Cmd::Done(String::new()));
        assert!(parse("open").unwrap().is_err());
    }

    #[test]
    fn parses_commands() {
        assert_eq!(p("click #12"), Cmd::Click { target: Target::Ref(12), right: false, double: false });
        assert_eq!(p("click 500 250.5 right"), Cmd::Click { target: Target::Point(500.0, 250.5), right: true, double: false });
        assert_eq!(p("double #3"), Cmd::Click { target: Target::Ref(3), right: false, double: true });
        assert_eq!(p(r#"type #4 "say \"hi\"\nbye" enter"#), Cmd::Type { r: 4, text: "say \"hi\"\nbye".into(), append: false, enter: true });
        assert_eq!(p("press Control+S"), Cmd::Press("Control+S".into()));
        assert_eq!(p(r#"open "Notepad""#), Cmd::Open("Notepad".into()));
        assert_eq!(p("scroll down"), Cmd::Scroll { target: None, up: Some(false) });
        assert_eq!(p("scroll #7"), Cmd::Scroll { target: Some(Target::Ref(7)), up: None });
        assert_eq!(p("drag #1 by 40 0"), Cmd::DragBy { from: 1, dx: 40.0, dy: 0.0 });
        assert_eq!(p("drag 10 20 30 40"), Cmd::Drag { from: Target::Point(10.0, 20.0), to: Target::Point(30.0, 40.0) });
        assert_eq!(p(r#"select #2 "Red" "Blue""#), Cmd::Select { r: 2, values: vec!["Red".into(), "Blue".into()] });
        assert_eq!(
            p(r#"screenshot window "Notepad" copy name "note""#),
            Cmd::Screenshot { what: Shot::Window("Notepad".into()), copy: true, name: Some("note".into()) }
        );
        assert_eq!(p("wait 99999"), Cmd::Wait { ms: Some(10_000), text: None });
        assert_eq!(p(r#"done "All set""#), Cmd::Done("All set".into()));
        assert_eq!(p("done"), Cmd::Done(String::new()));
        assert_eq!(p(r#"confirm_action "Pay $5""#), Cmd::Confirm("Pay $5".into()));
        assert_eq!(p("- `tabs`"), Cmd::Tabs);
        assert_eq!(p("dialog accept \"42\""), Cmd::Dialog { accept: true, text: Some("42".into()) });
        assert_eq!(p("paste #5"), Cmd::Paste { r: 5, file: None });
        assert_eq!(p(r#"paste #5 "shot.png""#), Cmd::Paste { r: 5, file: Some("shot.png".into()) });
    }

    #[test]
    fn skips_noise_and_reports_errors() {
        assert!(parse("").is_none());
        assert!(parse("// thinking").is_none());
        assert!(parse("```").is_none());
        assert!(parse("click").unwrap().is_err());
        assert!(parse("click #3 sideways").unwrap().unwrap_err().contains("unknown option"));
        assert!(parse("fly away").unwrap().unwrap_err().contains("unknown command"));
        assert!(parse(r#"type #1 "open"#).unwrap().is_err());
    }

    #[test]
    fn line_buffer_splits_streamed_text() {
        let mut b = LineBuf::default();
        assert!(b.push("click #1\ntyp").len() == 1);
        assert_eq!(b.push("e #2 \"x\"\n"), vec!["type #2 \"x\""]);
        assert_eq!(b.push("done"), Vec::<String>::new());
        assert_eq!(b.finish().as_deref(), Some("done"));
    }
}
