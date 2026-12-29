//! Puts what the stylesheets of sanitised HTML say on its elements, for a quote (docs/engine.md,
//! "What is quoted"). It is worked out before how much there is to match, and to write.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{Error, Write};

use css_inline::{CssInliner, KeepUninlinedCss, TagHandling};
use cssparser::{Delimiter, ParseError, Parser, Token};

use crate::markup::Size;
use crate::quote::{contained_css, kept_url};
use crate::sanitise::rewrite_style_elements;

/// How many steps it may take to match every selector with every element that it could be for, each
/// about a nanosecond. Past this the original is quoted without its stylesheets.
const MOST_STEPS: u64 = 400_000_000;
/// What it takes to add a declaration to what an element has, in those steps.
const DECLARATION_STEPS: u64 = 30;

pub(crate) enum Inlined {
    /// The document, with neither its stylesheets nor any class or ID.
    Whole(String),
    /// It would be longer than it may be.
    TooLong,
}

/// Puts what the `<style>` elements say on the elements it is for. It loads no other stylesheet:
/// `<link>` has gone, and the crate is built with nothing that could. Those for something else than
/// a screen are left out, as is all that depends on how wide that is.
pub(crate) fn inline(html: &str, size: Size, longest: usize) -> Inlined {
    let options = CssInliner::options()
        .link_tags(TagHandling::Remove)
        .keep_uninlined_css(KeepUninlinedCss::None)
        .keep_classes(false)
        .keep_ids(false)
        .keep_important(false)
        // What uses one isn't kept in a quote.
        .resolve_css_variables(false);
    let names = Names::of(html);
    let left = Cell::new(MOST_STEPS);
    let simple = rewrite_style_elements(html, |css| simple_rules(css, &names, size, &left));
    let options = match left.get() {
        0 => options.style_tags(TagHandling::Remove),
        _ => options,
    };
    let mut written = Bounded {
        bytes: Vec::with_capacity(html.len().min(longest)),
        longest,
    };
    let inlined = options.build().inline_to(&simple, &mut written);
    match inlined.map(|()| String::from_utf8(written.bytes)) {
        Ok(Ok(inlined)) => Inlined::Whole(inlined),
        // It fails only when that does, or for a stylesheet to be loaded, and none is.
        _ => Inlined::TooLong,
    }
}

/// Takes no more than so many bytes, and then fails.
struct Bounded {
    bytes: Vec<u8>,
    longest: usize,
}

impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.longest - self.bytes.len() {
            return Err(Error::other("too long"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// How many elements have each name, class or ID, in lower case.
struct Names {
    tags: HashMap<String, u64>,
    classes: HashMap<String, u64>,
    /// The longest list of classes or ID, and the length of all attributes and text, in bytes.
    widest: u64,
    length: u64,
}

impl Names {
    /// Counts them in what the sanitiser wrote. Text that looks the same counts too.
    fn of(html: &str) -> Names {
        let mut names = Names {
            tags: HashMap::new(),
            classes: HashMap::new(),
            widest: 0,
            length: html.len() as u64,
        };
        for tag in html.split('<').skip(1) {
            let end = tag.find(|c: char| !c.is_ascii_alphanumeric());
            let name = tag[..end.unwrap_or(tag.len())].to_ascii_lowercase();
            if !name.is_empty() {
                *names.tags.entry(name).or_default() += 1;
            }
        }
        for attribute in [" class=\"", " id=\""] {
            for list in html.split(attribute).skip(1) {
                let list = list.split('"').next().unwrap_or_default();
                names.widest = names.widest.max(list.len() as u64);
                for class in list.split_ascii_whitespace() {
                    *names.classes.entry(class.to_lowercase()).or_default() += 1;
                }
            }
        }
        names
    }
}

/// The rules of a stylesheet that a quote can keep, each with those of its selectors that take a
/// bounded time to match. All else goes, `@media` and the like too. What it takes to match them is
/// taken off `left`, which is 0 once there is too much.
fn simple_rules(css: &str, names: &Names, size: Size, left: &Cell<u64>) -> String {
    let mut parser = Parser::new(css);
    let mut kept = String::new();
    while left.get() > 0 && !parser.is_exhausted() {
        let start = parser.state();
        match parser.next() {
            Ok(Token::CDO | Token::CDC | Token::Semicolon) => continue,
            Ok(Token::AtKeyword(_)) => {
                skip_at_rule(&mut parser);
                continue;
            }
            _ => parser.reset(&start),
        }
        let mut selectors = Vec::new();
        let _ = parser.parse_until_before(Delimiter::CurlyBracketBlock, |input| {
            while !input.is_exhausted() {
                let selector = input.parse_until_after(Delimiter::Comma, selector);
                selectors.extend(selector);
            }
            Ok::<_, ParseError<()>>(())
        });
        if parser.expect_curly_bracket_block().is_err() {
            break;
        }
        let block = parser.parse_nested_block(|input| {
            let start = input.position();
            while input.next().is_ok() {}
            Ok::<_, ParseError<()>>(input.slice_from(start))
        });
        let declarations = contained_css(block.unwrap_or_default(), &kept_url);
        // One in a string could end the element that this is in.
        if declarations.is_empty() || declarations.contains('<') {
            continue;
        }
        let count = 1 + declarations.matches(';').count() as u64;
        for selector in selectors {
            let steps = selector.steps(names, size, count);
            left.set(left.get().saturating_sub(steps));
            kept.push_str(selector.text);
            kept.push('{');
            kept.push_str(&declarations);
            kept.push_str("}\n");
        }
    }
    kept
}

/// Goes past the rest of an at-rule, which ends with a block or a semicolon.
fn skip_at_rule(parser: &mut Parser<'_>) {
    while let Ok(token) = parser.next() {
        if matches!(token, Token::Semicolon | Token::CurlyBracketBlock) {
            return;
        }
    }
}

/// A selector that looks at an element, what it is in, and the one just before it.
#[derive(Default)]
struct Selector<'i> {
    text: &'i str,
    parts: u64,
    /// Whether it looks through all that an element is in.
    is_within: bool,
    has_attribute: bool,
    /// What an element that it is for must have: its name, and its classes and ID.
    tag: Option<String>,
    classes: Vec<String>,
}

impl Selector<'_> {
    /// About how many steps it takes to find every element it is for, and to give each so many
    /// declarations.
    fn steps(&self, names: &Names, size: Size, declarations: u64) -> u64 {
        let count = |found: Option<&u64>| found.copied().unwrap_or(0);
        let is_plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        let of_classes = self.classes.iter().map(|class| {
            // Any other may be written otherwise in HTML.
            let is_plain = class.chars().all(is_plain);
            is_plain.then(|| count(names.classes.get(class)))
        });
        let elements = match (of_classes.max(), &self.tag) {
            (Some(Some(most)), _) => most,
            (None, Some(tag)) => count(names.tags.get(tag)),
            _ => size.elements,
        };
        let (walked, times) = if self.is_within {
            let deepest = u64::from(size.deepest);
            (elements.saturating_mul(deepest).min(size.depths), deepest)
        } else {
            (elements, 1)
        };
        let to_match = walked
            .saturating_mul(self.parts)
            .saturating_mul(2 + names.widest / 16);
        let to_compare = match self.has_attribute {
            true => names.length / 8 * times,
            false => 0,
        };
        (100 * self.parts)
            .saturating_add(to_match)
            .saturating_add(to_compare)
            .saturating_add(elements.saturating_mul(declarations * DECLARATION_STEPS))
    }
}

/// Reads one, or fails for one that looks at more than that, such as `a ~ b` or `a:has(b)`.
fn selector<'i>(input: &mut Parser<'i>) -> Result<Selector<'i>, ParseError<()>> {
    input.skip_whitespace();
    let start = input.position();
    let mut end = start;
    let mut found = Selector::default();
    // What came before: a dot, a colon, a combinator, or a space otherwise.
    let mut before = '>';
    let mut is_after_space = false;
    while let Ok(token) = input.next_including_whitespace() {
        let token = token.clone();
        if let Token::WhiteSpace(_) = token {
            is_after_space = true;
            continue;
        }
        found.parts += 1;
        let is_combinator = matches!(token, Token::Delim('>' | '+'));
        if is_combinator || (is_after_space && before != '>') {
            // Another element begins, and what was found is of one that this looks at too.
            found.is_within |= !is_combinator;
            found.tag = None;
            found.classes.clear();
        }
        is_after_space = false;
        let last = std::mem::replace(&mut before, ' ');
        match &token {
            Token::Delim('.') => before = '.',
            Token::Colon => before = ':',
            Token::Delim('>' | '+') => before = '>',
            Token::Delim('*') => {}
            Token::Ident(name) if last == '.' => found.classes.push(name.to_lowercase()),
            Token::IDHash(name) => found.classes.push(name.to_lowercase()),
            // It looks at all that is beside an element.
            Token::Ident(name) if last == ':' && name.to_lowercase().ends_with("-of-type") => {
                return Err(ParseError::unexpected_token());
            }
            Token::Ident(_) if last == ':' => {}
            Token::Ident(name) => found.tag = Some(name.to_lowercase()),
            Token::SquareBracketBlock => {
                found.has_attribute = true;
                input.parse_nested_block(|input| {
                    while input.next().is_ok() {}
                    Ok::<_, ParseError<()>>(())
                })?;
            }
            Token::Function(name)
                if matches!(&*name.to_lowercase(), "not" | "nth-child" | "lang") =>
            {
                found.parts += input.parse_nested_block(simple_argument)?;
            }
            _ => return Err(ParseError::unexpected_token()),
        }
        end = input.position();
    }
    found.text = input.slice(start..end);
    if found.text.is_empty() || found.text.contains('<') {
        return Err(ParseError::unexpected_token());
    }
    Ok(found)
}

/// How many parts an argument has, if it looks at nothing but the element itself.
fn simple_argument(input: &mut Parser<'_>) -> Result<u64, ParseError<()>> {
    let mut parts = 0;
    while let Ok(token) = input.next() {
        parts += 1;
        let is_simple = match token {
            // As in `:nth-child(2 of p)`.
            Token::Ident(name) => !name.eq_ignore_ascii_case("of"),
            Token::IDHash(_) | Token::Colon | Token::Comma | Token::Delim('.' | '+' | '-') => true,
            Token::Number { .. } | Token::Dimension { .. } => true,
            _ => false,
        };
        if !is_simple {
            return Err(ParseError::unexpected_token());
        }
    }
    Ok(parts)
}
