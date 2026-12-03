//! Discord's markdown as styled runs, for the edit history lines. Plain std,
//! so its tests run on the host with
//! `rustc --edition 2024 --test src/markdown.rs`.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
   pub bold:      bool,
   pub italic:    bool,
   pub underline: bool,
   pub strike:    bool,
   pub code:      bool,
   pub spoiler:   bool,
   pub link:      bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
   pub text:  String,
   pub style: Style,
}

/// `text` as runs without its markup, neighbors of one style joined. Lines
/// stay apart as `\n` runs.
pub fn parse(text: &str) -> Vec<Run> {
   let mut runs = Vec::new();
   let parts = text.split("```").count();
   for (at, part) in text.split("```").enumerate() {
      // An odd part is fenced, unless no fence closes it.
      if at % 2 == 1 && at < parts - 1 {
         code_block(part, &mut runs);
         continue;
      }
      let part = if at % 2 == 1 { &text[text.len() - part.len() - 3..] } else { part };
      for (index, line) in part.split('\n').enumerate() {
         if index > 0 {
            push(&mut runs, "\n", Style::default());
         }
         let (line, style) = block(line, &mut runs);
         inline(line, style, &mut runs);
      }
   }
   runs
}

/// A fenced block's text in monospace, without its language line.
fn code_block(part: &str, runs: &mut Vec<Run>) {
   let body = match part.split_once('\n') {
      Some((lang, body)) if !lang.contains(char::is_whitespace) => body,
      _ => part,
   };
   let body = body.strip_suffix('\n').unwrap_or(body);
   push(runs, body, Style {
      code: true,
      ..Style::default()
   });
}

/// `line` without a heading, quote or list mark, and the style it gives.
fn block<'a>(line: &'a str, runs: &mut Vec<Run>) -> (&'a str, Style) {
   for mark in ["### ", "## ", "# "] {
      if let Some(rest) = line.strip_prefix(mark) {
         return (rest, Style {
            bold: true,
            ..Style::default()
         });
      }
   }
   if let Some(rest) = line.strip_prefix("-# ") {
      return (rest, Style::default());
   }
   if let Some(rest) = line.strip_prefix("> ") {
      push(runs, "│ ", Style::default());
      return (rest, Style::default());
   }
   if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
      push(runs, "• ", Style::default());
      return (rest, Style::default());
   }
   (line, Style::default())
}

/// What markup at a position stands for.
enum Token<'a> {
   /// Text parsed again in `style`.
   Wrapped(&'a str, Style),
   /// Text kept as it is.
   Literal(&'a str, Style),
}

fn inline(text: &str, style: Style, runs: &mut Vec<Run>) {
   let mut plain = 0;
   let mut at = 0;
   while at < text.len() {
      if let Some((token, next)) = token(text, at, style) {
         push(runs, &text[plain..at], style);
         match token {
            Token::Wrapped(inner, style) => inline(inner, style, runs),
            Token::Literal(inner, style) => push(runs, inner, style),
         }
         at = next;
         plain = next;
         continue;
      }
      at += text[at..].chars().next().map_or(1, char::len_utf8);
   }
   push(runs, &text[plain..], style);
}

/// The markup starting at `at`, and where the text after it starts.
fn token(text: &str, at: usize, style: Style) -> Option<(Token<'_>, usize)> {
   let rest = &text[at..];
   let before = text[..at].chars().next_back();
   let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
   if let Some(escaped) = rest.strip_prefix('\\')
      && let Some(c) = escaped.chars().next()
      && c.is_ascii_punctuation()
   {
      return Some((Token::Literal(&escaped[..1], style), at + 2));
   }
   if rest.starts_with("```") {
      return Some((Token::Literal("```", style), at + 3));
   }
   if rest.starts_with('`') {
      let (inner, next) = closed(text, at, "`")?;
      let code = Style {
         code: true,
         ..style
      };
      return Some((Token::Literal(inner, code), next));
   }
   if rest.starts_with('[')
      && let Some(link) = masked(text, at, style)
   {
      return Some(link);
   }
   if (rest.starts_with("https://") || rest.starts_with("http://")) && !word(before) {
      let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
      let url = rest[..end].trim_end_matches(['.', ',', ')', '!', '?', ':', ';', '>']);
      let link = Style {
         link: true,
         ..style
      };
      return Some((Token::Literal(url, link), at + url.len()));
   }
   let wrapped = |delim: &str, style: Style| {
      closed(text, at, delim).map(|(inner, next)| (Token::Wrapped(inner, style), next))
   };
   if rest.starts_with("||") {
      return wrapped("||", Style {
         spoiler: true,
         ..style
      });
   }
   if rest.starts_with("**") {
      return wrapped("**", Style {
         bold: true,
         ..style
      });
   }
   if rest.starts_with("__") {
      return wrapped("__", Style {
         underline: true,
         ..style
      });
   }
   if rest.starts_with("~~") {
      return wrapped("~~", Style {
         strike: true,
         ..style
      });
   }
   let italic = Style {
      italic: true,
      ..style
   };
   if rest.starts_with('*') && !rest[1..].starts_with(char::is_whitespace) {
      return wrapped("*", italic);
   }
   if rest.starts_with('_') && !word(before) {
      let (inner, next) = closed(text, at, "_")?;
      return (!word(text[next..].chars().next())).then_some((Token::Wrapped(inner, italic), next));
   }
   None
}

/// The non-empty text between `delim` at `at` and the next `delim`, taking
/// the last of a run of closing marks, and where the text after it starts.
fn closed<'a>(text: &'a str, at: usize, delim: &str) -> Option<(&'a str, usize)> {
   let from = at + delim.len();
   let first = text.get(from..)?.chars().next()?.len_utf8();
   let mut end = from + first + text[from + first..].find(delim)?;
   let mark = delim.as_bytes()[0];
   while text.as_bytes().get(end + delim.len()) == Some(&mark) {
      end += 1;
   }
   Some((&text[from..end], end + delim.len()))
}

/// `[label](url)` with an `http` url: the label as a link.
fn masked(text: &str, at: usize, style: Style) -> Option<(Token<'_>, usize)> {
   let rest = &text[at..];
   let label_end = rest.find("](")?;
   let url = &rest[label_end + 2..];
   let url_end = url.find(')')?;
   let label = &rest[1..label_end];
   if label.is_empty() || !(url.starts_with("https://") || url.starts_with("http://")) {
      return None;
   }
   let link = Style {
      link: true,
      ..style
   };
   Some((Token::Wrapped(label, link), at + label_end + 2 + url_end + 1))
}

/// Adds `text` in `style`, joined to the last run when it has the same style.
fn push(runs: &mut Vec<Run>, text: &str, style: Style) {
   if text.is_empty() {
      return;
   }
   match runs.last_mut() {
      Some(last) if last.style == style => last.text.push_str(text),
      _ => {
         runs.push(Run {
            text: text.to_owned(),
            style,
         });
      },
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn run(text: &str, style: Style) -> Run {
      Run {
         text: text.to_owned(),
         style,
      }
   }

   const PLAIN: Style = Style {
      bold:      false,
      italic:    false,
      underline: false,
      strike:    false,
      code:      false,
      spoiler:   false,
      link:      false,
   };

   #[test]
   fn inline_styles() {
      let bold = Style { bold: true, ..PLAIN };
      let italic = Style { italic: true, ..PLAIN };
      assert_eq!(parse("a **b** *c* _d_ ~~e~~ ||f|| `g*h*`"), [
         run("a ", PLAIN),
         run("b", bold),
         run(" ", PLAIN),
         run("c", italic),
         run(" ", PLAIN),
         run("d", italic),
         run(" ", PLAIN),
         run("e", Style { strike: true, ..PLAIN }),
         run(" ", PLAIN),
         run("f", Style { spoiler: true, ..PLAIN }),
         run(" ", PLAIN),
         run("g*h*", Style { code: true, ..PLAIN }),
      ]);
   }

   #[test]
   fn nesting_and_star_runs() {
      let both = Style {
         bold: true,
         italic: true,
         ..PLAIN
      };
      assert_eq!(parse("***x***"), [run("x", both)]);
      assert_eq!(parse("**a *b* c**"), [
         run("a ", Style { bold: true, ..PLAIN }),
         run("b", both),
         run(" c", Style { bold: true, ..PLAIN }),
      ]);
   }

   #[test]
   fn links() {
      let link = Style { link: true, ..PLAIN };
      assert_eq!(parse("see [the docs](https://a.b/c) or https://x.y/z."), [
         run("see ", PLAIN),
         run("the docs", link),
         run(" or ", PLAIN),
         run("https://x.y/z", link),
         run(".", PLAIN),
      ]);
      assert_eq!(parse("[not](a link)"), [run("[not](a link)", PLAIN)]);
   }

   #[test]
   fn literals_stay() {
      assert_eq!(parse("snake_case_name 2 * 3 * 4 \\*no\\*"), [run(
         "snake_case_name 2 * 3 * 4 *no*",
         PLAIN
      )]);
      assert_eq!(parse("**open"), [run("**open", PLAIN)]);
   }

   #[test]
   fn blocks() {
      let code = Style { code: true, ..PLAIN };
      assert_eq!(parse("# Title\n> quote\n```rs\nlet a = 1;\n```"), [
         run("Title", Style { bold: true, ..PLAIN }),
         run("\n│ quote\n", PLAIN),
         run("let a = 1;", code),
      ]);
      assert_eq!(parse("a ``` b"), [run("a ``` b", PLAIN)]);
   }
}
