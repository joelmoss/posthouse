//! How much work it is to take HTML apart, found out before that is done.
//!
//! An HTML parser takes time that grows with the square of crafted markup, or makes far more of it
//! than there was: formatting that nobody closed begins again in each paragraph, and each end tag
//! can look through everything that is open. So this runs the same parser with nothing behind it
//! that keeps a document, a tag at a time, and counts. It stops once there is too much.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use html5ever::driver::parse_fragment;
use html5ever::interface::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::StrTendril;
use html5ever::{Attribute, ExpandedName, ParseOpts, QualName, TokenizerResult, local_name, ns};

/// How many elements can be in one another. A thread of 5,000 quotes in quotes has as many.
const DEEPEST: u32 = 10_010;
/// How many steps the parser may take: each looks at one element or attribute.
const MOST_STEPS: u64 = 300_000_000;
/// What each tag takes besides, in those steps. So there can be about 600,000 elements, which take
/// some 500 MB for a moment.
const TAG_STEPS: u64 = 250;
/// How long what it makes may be, in bytes.
const LONGEST: usize = 48 * 1024 * 1024;

/// What there is to HTML that isn't too much.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Size {
    pub(crate) elements: u64,
    /// How many elements the deepest is in.
    pub(crate) deepest: u32,
    /// How many each is in, added up.
    pub(crate) depths: u64,
}

/// Measures HTML, or gives `None` if it is too much to take apart.
pub(crate) fn measure(html: &str) -> Option<Size> {
    let name = QualName::new(None, ns!(html), local_name!("div"));
    let parser = parse_fragment(
        Counter::default(),
        ParseOpts::default(),
        name,
        vec![],
        false,
    );
    let counter = &parser.tokenizer.sink.sink;
    let feed = |piece: &str| {
        parser.input_buffer.push_back(StrTendril::from(piece));
        while let TokenizerResult::Script(_) = parser.tokenizer.feed(&parser.input_buffer) {}
    };
    let mut place = Place::Text;
    let mut rest = html;
    while !rest.is_empty() {
        // Up to the end of a tag, or the start of the next.
        let end = rest.bytes().enumerate().skip(1).find_map(|(at, byte)| {
            let ends = byte == b'<' || byte == b'>';
            ends.then_some(at + usize::from(byte == b'>'))
        });
        let mut piece;
        (piece, rest) = rest.split_at(end.unwrap_or(rest.len()));
        counter.step(TAG_STEPS);
        place.read(piece, counter)?;
        if let Some(after) = piece.strip_prefix('<') {
            // With that, the parser says whatever it still had to say of what was before.
            feed("<");
            piece = after;
        }
        let (said, errors) = (counter.said.get(), counter.errors.get());
        feed(piece);
        let has_said = counter.said.get() > said;
        if has_said || (place == Place::Other && counter.errors.get() > errors) {
            // It says nothing within a tag or a comment, so this is neither, or not any more.
            place = Place::Text;
        }
        counter.check()?;
    }
    Some(Size {
        elements: counter.elements.get(),
        deepest: counter.deepest.get(),
        depths: counter.depths.get(),
    })
}

/// Where in the markup the parser is, as far as counting attributes goes. It looks through all that
/// a tag has at each one more, and says nothing until the tag ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Text,
    /// In a comment or the like, until the parser says something.
    Other,
    Tag {
        attributes: u64,
        at: At,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    TagName,
    BeforeName,
    Name,
    AfterName,
    BeforeValue,
    Value,
    Quoted(u8),
}

impl Place {
    /// Goes through what the parser is about to, by the same rules.
    fn read(&mut self, piece: &str, counter: &Counter) -> Option<()> {
        let mut bytes = piece.as_bytes();
        if *self == Place::Text && bytes[0] == b'<' {
            let name = bytes[1..].strip_prefix(b"/").unwrap_or(&bytes[1..]);
            *self = match (name.first(), bytes.get(1)) {
                (Some(byte), _) if byte.is_ascii_alphabetic() => {
                    bytes = name;
                    let at = At::TagName;
                    Place::Tag { attributes: 0, at }
                }
                (_, Some(b'!' | b'?' | b'/')) => Place::Other,
                _ => Place::Text,
            };
        }
        let Place::Tag { attributes, at } = self else {
            return Some(());
        };
        for &byte in bytes {
            let is_space = byte.is_ascii_whitespace();
            *at = match (*at, byte) {
                (At::Quoted(quote), _) if byte != quote => *at,
                (At::Quoted(_), _) => At::BeforeName,
                (_, b'>') => {
                    *self = Place::Text;
                    return Some(());
                }
                (At::BeforeValue, _) if is_space => At::BeforeValue,
                (At::BeforeValue, b'"' | b'\'') => At::Quoted(byte),
                (At::BeforeValue, _) => At::Value,
                (At::Value, _) if !is_space => At::Value,
                (At::Name | At::AfterName, b'=') => At::BeforeValue,
                (At::Name | At::AfterName, _) if is_space => At::AfterName,
                (_, b'/') => At::BeforeName,
                (_, _) if is_space => At::BeforeName,
                (At::TagName | At::Name, _) => *at,
                (At::BeforeName | At::AfterName | At::Value, _) => {
                    *attributes += 1;
                    counter.step(*attributes);
                    counter.check()?;
                    At::Name
                }
            };
        }
        Some(())
    }
}

/// An element, as far as the parser needs one.
struct Node {
    name: QualName,
    parent: RefCell<Weak<Node>>,
    depth: Cell<u32>,
    /// About how many it has.
    children: Cell<u64>,
    is_integration_point: bool,
}

/// Stands where a document would be built.
#[derive(Default)]
struct Counter {
    steps: Cell<u64>,
    length: Cell<usize>,
    elements: Cell<u64>,
    deepest: Cell<u32>,
    depths: Cell<u64>,
    /// How many texts, comments and elements the parser has added.
    said: Cell<u64>,
    errors: Cell<u64>,
}

impl Counter {
    fn step(&self, count: u64) {
        self.steps.set(self.steps.get().saturating_add(count));
    }

    fn check(&self) -> Option<()> {
        let is_little = self.steps.get() <= MOST_STEPS
            && self.length.get() <= LONGEST
            && self.deepest.get() <= DEEPEST;
        is_little.then_some(())
    }

    fn node(&self, name: QualName, is_integration_point: bool) -> Rc<Node> {
        Rc::new(Node {
            name,
            parent: RefCell::default(),
            depth: Cell::new(0),
            children: Cell::new(0),
            is_integration_point,
        })
    }

    fn add(&self, parent: &Rc<Node>, child: &NodeOrText<Rc<Node>>) {
        self.said.set(self.said.get() + 1);
        parent.children.set(parent.children.get() + 1);
        let NodeOrText::AppendNode(child) = child else {
            return;
        };
        let depth = parent.depth.get() + 1;
        child.depth.set(depth);
        *child.parent.borrow_mut() = Rc::downgrade(parent);
        self.deepest.set(self.deepest.get().max(depth));
        self.depths.set(self.depths.get() + u64::from(depth));
        // About how much formatting the parser may have looked through, which it doesn't tell.
        self.step(u64::from(depth));
    }

    /// The element's parent, once it has been looked for among all that is in that.
    fn found_in(&self, node: &Node) -> Option<Rc<Node>> {
        let parent = node.parent.borrow().upgrade()?;
        self.step(parent.children.get());
        Some(parent)
    }
}

impl TreeSink for Counter {
    type Handle = Rc<Node>;
    type Output = ();
    type ElemName<'a> = ExpandedName<'a>;

    fn finish(self) {}

    fn parse_error(&self, _: Cow<'static, str>) {
        self.errors.set(self.errors.get() + 1);
    }

    fn get_document(&self) -> Rc<Node> {
        self.node(QualName::new(None, ns!(), local_name!("")), false)
    }

    fn elem_name<'a>(&'a self, target: &'a Rc<Node>) -> ExpandedName<'a> {
        self.step(1);
        target.name.expanded()
    }

    fn create_element(
        &self,
        name: QualName,
        attributes: Vec<Attribute>,
        flags: ElementFlags,
    ) -> Rc<Node> {
        let long = |attribute: &Attribute| attribute.name.local.len() + attribute.value.len() + 4;
        let length = 2 * name.local.len() + 5 + attributes.iter().map(long).sum::<usize>();
        self.length.set(self.length.get().saturating_add(length));
        self.elements.set(self.elements.get() + 1);
        self.node(name, flags.mathml_annotation_xml_integration_point)
    }

    fn create_comment(&self, _: StrTendril) -> Rc<Node> {
        self.said.set(self.said.get() + 1);
        self.get_document()
    }

    fn create_pi(&self, _: StrTendril, _: StrTendril) -> Rc<Node> {
        self.said.set(self.said.get() + 1);
        self.get_document()
    }

    fn append(&self, parent: &Rc<Node>, child: NodeOrText<Rc<Node>>) {
        self.add(parent, &child);
    }

    fn append_based_on_parent_node(
        &self,
        element: &Rc<Node>,
        previous: &Rc<Node>,
        child: NodeOrText<Rc<Node>>,
    ) {
        let parent = self.found_in(element);
        self.add(parent.as_ref().unwrap_or(previous), &child);
    }

    fn append_doctype_to_document(&self, _: StrTendril, _: StrTendril, _: StrTendril) {}

    fn get_template_contents(&self, target: &Rc<Node>) -> Rc<Node> {
        target.clone()
    }

    fn same_node(&self, one: &Rc<Node>, other: &Rc<Node>) -> bool {
        self.step(1);
        Rc::ptr_eq(one, other)
    }

    fn set_quirks_mode(&self, _: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Rc<Node>, child: NodeOrText<Rc<Node>>) {
        if let Some(parent) = self.found_in(sibling) {
            self.add(&parent, &child);
        }
    }

    fn add_attrs_if_missing(&self, _: &Rc<Node>, _: Vec<Attribute>) {}

    fn remove_from_parent(&self, node: &Rc<Node>) {
        if let Some(parent) = self.found_in(node) {
            parent.children.set(parent.children.get().saturating_sub(1));
        }
    }

    fn reparent_children(&self, node: &Rc<Node>, new_parent: &Rc<Node>) {
        // Those that move still say that they are in the old one, so it keeps its count.
        let moved = node.children.get();
        self.step(moved);
        let children = new_parent.children.get() + moved;
        new_parent.children.set(children);
    }

    fn is_mathml_annotation_xml_integration_point(&self, node: &Rc<Node>) -> bool {
        node.is_integration_point
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_measures_what_there_is() {
        let size = measure("<div><p>a<p>b<br></div><!-- <p x=\" --><i>c</i>").unwrap();
        // What the parser adds of its own counts too: the root, and what it all is in.
        let least = measure("").unwrap();
        assert!(least.elements <= 2, "{least:?}");
        assert_eq!(size.elements - least.elements, 5);
        assert_eq!(size.deepest - measure("<i>").unwrap().deepest, 2);
        let long = "<table><tr><td><font color=red><b>Hi</b><p>there</font></table>".repeat(20_000);
        assert!(measure(&long).is_some());
    }

    /// However it is hidden that a tag has so many.
    #[test]
    fn too_many_attributes_are_found_before_the_parser_compares_them() {
        let many: String = (0..30_000).map(|n| format!("a{n} ")).collect();
        assert!(measure(&format!("<p {many}>")).is_none());
        for before in [
            "",
            "<",
            "&",
            "</ a=\">",
            "<!doctype>",
            "<!a=\">",
            "<?a=\">",
            "<!--<p a=\"-->",
            "</>",
            "<style><p a=\"</style>",
            "<title><p a='</title>",
            "<textarea><p a='</textarea>",
            "<svg><![CDATA[<p a=\"]]></svg>",
            "<p a=1 =\">",
            "<p/=\">",
            "<<p a=\"<\" b>",
        ] {
            for tag in ["<p ", "</p ", "<p a=\"<\" ", "<p a='>'", "<p/", "<p a=/ "] {
                let html = format!("{before}{tag}{many}>");
                assert!(measure(&html).is_none(), "{before} {tag}");
            }
        }
        // A picture in an address, wrapped, is one.
        let data = "iVBORw0KGgo/iVBORw0KGgo=\n".repeat(100_000);
        assert!(measure(&format!("<img src=\"data:image/png;base64,{data}\">")).is_some());
        // So is prose in a comment, with markup in it.
        let comment = "<p class=\"a\">it's what was said before </p> ".repeat(50_000);
        assert!(measure(&format!("<!-- {comment} -->")).is_some());
    }
}
