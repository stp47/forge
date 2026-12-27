use super::{write_escaped, Element, Frame, MathmlWriter};
use crate::event::{Content, DelimiterSize, DelimiterType, Event, Font, ScriptType, Visual};
use std::{collections::VecDeque, io, iter::Peekable};

pub(super) struct Lookahead<I: Iterator> {
    input: Peekable<I>,
    pending: VecDeque<I::Item>,
}

impl DelimiterSize {
    fn attributes(self) -> &'static [u8] {
        match self {
            Self::Big => b" minsize=\"1.2em\" maxsize=\"1.2em\"",
            Self::BIG => b" minsize=\"1.8em\" maxsize=\"1.8em\"",
            Self::Bigg => b" minsize=\"2.4em\" maxsize=\"2.4em\"",
            Self::BIGG => b" minsize=\"3em\" maxsize=\"3em\"",
        }
    }
}

impl<I: Iterator> Lookahead<I> {
    pub(super) fn new(input: I) -> Self {
        Self {
            input: input.peekable(),
            pending: VecDeque::new(),
        }
    }
    pub(super) fn peek(&mut self) -> Option<&I::Item> {
        if self.pending.is_empty() {
            self.input.peek()
        } else {
            self.pending.front()
        }
    }
    fn at(&mut self, n: usize) -> Option<&I::Item> {
        while self.pending.len() < n {
            self.pending.push_back(self.input.next()?);
        }
        if n == self.pending.len() {
            self.input.peek()
        } else {
            self.pending.get(n)
        }
    }
    pub(super) fn next(&mut self) -> Option<I::Item> {
        self.pending.pop_front().or_else(|| self.input.next())
    }
}

impl<'a, E, I: Iterator<Item = Result<Event<'a>, E>>> Lookahead<I> {
    pub(super) fn negated_symbol(&mut self) -> Option<Content<'a>> {
        let grouped = matches!(
            self.peek()?,
            Ok(Event::Begin(crate::event::Grouping::Normal))
        );
        let Ok(Event::Content(content)) = self.at(usize::from(grouped))? else {
            return None;
        };
        let content = *content;
        if matches!(
            content,
            Content::Text(_) | Content::Function(_) | Content::Number(_)
        ) {
            return None;
        }
        if grouped {
            if !matches!(self.at(2)?, Ok(Event::End)) {
                return None;
            }
            self.next();
            self.next();
        }
        self.next();
        Some(content)
    }
}

pub(super) enum Atom {
    Bin,
    Op,
    Rel,
    Open,
    Close,
    Punct,
    Ord,
    Inner,
}

impl<'a, I, W, E> MathmlWriter<'a, I, W>
where
    I: Iterator<Item = Result<Event<'a>, E>>,
    W: io::Write,
    E: std::error::Error,
{
    pub(super) fn write_content(&mut self, content: Content<'a>, negate: bool) -> io::Result<()> {
        match content {
            Content::Text(text) => {
                self.open_tag(tag!("mtext"), None)?;
                let trimmed = text.trim();
                if text.starts_with(char::is_whitespace) {
                    self.writer.write_all(b"&#160;")?;
                }
                match self.state.font {
                    None => write_escaped(&mut self.writer, trimmed)?,
                    Some(font) => {
                        for c in trimmed.chars() {
                            self.write_char(font.map_char(c), false)?;
                        }
                    }
                }
                if !trimmed.is_empty() && text.ends_with(char::is_whitespace) {
                    self.writer.write_all(b"&#160;")?;
                }
                self.set_previous_atom(Atom::Ord);
                self.writer.write_all(b"</mtext>")
            }
            Content::Number(number) => {
                self.open_tag(tag!("mn"), None)?;
                if let Some(font) = self.state.font {
                    let font = if font == Font::BoldSymbol {
                        Font::Bold
                    } else {
                        font
                    };
                    for c in number.chars() {
                        self.write_char(font.map_char(c), false)?;
                    }
                } else {
                    write_escaped(&mut self.writer, number)?;
                }
                self.set_previous_atom(Atom::Ord);
                self.writer.write_all(b"</mn>")
            }
            Content::Function(str) => {
                let in_row = self.in_row();
                if in_row {
                    self.before_function()?;
                }

                self.start_tag(tag!("mi"), None)?;
                self.writer
                    .write_all(if str.chars().nth(1).is_none() && !str.is_empty() {
                        b" mathvariant=\"normal\">"
                    } else {
                        b">"
                    })?;
                write_escaped(&mut self.writer, str)?;
                self.set_previous_atom(Atom::Op);
                self.writer.write_all(b"</mi>")?;

                if in_row {
                    self.function_application()
                } else {
                    Ok(())
                }
            }
            Content::Ordinary { content, stretchy } => {
                if stretchy {
                    let below = matches!(
                        self.stack.last(),
                        Some(Frame::Operand {
                            element: Element::Script {
                                ty: ScriptType::Subscript,
                                above: true,
                                ..
                            },
                            ..
                        })
                    );
                    let (class, stretch) = self.config.compatibility.accent(content, below);
                    self.start_tag(tag!("mo"), class)?;
                    self.writer.write_all(if stretch {
                        b" stretchy=\"true\" lspace=\"0\" rspace=\"0\">"
                    } else {
                        b" stretchy=\"false\" lspace=\"0\" rspace=\"0\">"
                    })?;
                    self.write_char(content, negate)?;
                    self.writer.write_all(b"</mo>")
                } else {
                    let content = match (
                        self.state.font,
                        self.config.math_style.should_be_upright(content),
                    ) {
                        (Some(Font::UpRight), _) | (None, true) => {
                            self.start_tag(tag!("mi"), None)?;
                            self.writer.write_all(b" mathvariant=\"normal\">")?;
                            content
                        }
                        (Some(font), should_be_upright) => {
                            self.open_tag(tag!("mi"), None)?;
                            let font = if font == Font::BoldSymbol {
                                if should_be_upright {
                                    Font::Bold
                                } else {
                                    Font::BoldItalic
                                }
                            } else {
                                font
                            };
                            font.map_char(content)
                        }
                        _ => {
                            self.open_tag(tag!("mi"), None)?;
                            content
                        }
                    };

                    self.write_char(content, negate)?;
                    self.set_previous_atom(Atom::Ord);
                    self.writer.write_all(b"</mi>")
                }
            }

            Content::BinaryOp { content, small } => {
                let tag = if matches!(
                    self.previous_atom,
                    Some(Atom::Inner | Atom::Close | Atom::Ord)
                ) && self.in_row()
                    && matches!(
                        self.next_atom(),
                        Some(Atom::Inner | Atom::Bin | Atom::Op | Atom::Ord | Atom::Open)
                    ) {
                    self.set_previous_atom(Atom::Bin);
                    tag!("mo")
                } else {
                    self.set_previous_atom(Atom::Ord);
                    tag!("mi")
                };

                self.open_tag(tag, self.config.compatibility.operator_class(small))?;
                self.write_char(content, negate)?;
                self.writer.write_all(tag.close)
            }
            Content::Relation { content, small } => {
                self.open_tag(tag!("mo"), self.config.compatibility.operator_class(small))?;
                let (first, second) = content.characters();
                self.write_char(first, negate && second.is_none())?;
                if let Some(c) = second {
                    self.write_char(c, negate)?;
                }
                self.set_previous_atom(Atom::Rel);
                self.writer.write_all(b"</mo>")
            }

            Content::LargeOp { content, small } => {
                self.start_tag(tag!("mo"), None)?;
                if small {
                    self.writer.write_all(b" largeop=\"false\"")?;
                }
                self.writer.write_all(b" movablelimits=\"false\">")?;
                self.write_char(content, negate)?;
                self.set_previous_atom(Atom::Op);
                self.writer.write_all(b"</mo>")
            }
            Content::Delimiter { content, size, ty } => {
                if size.is_some() {
                    self.config
                        .compatibility
                        .start_delimiter(&mut self.writer)?;
                }
                self.start_tag(tag!("mo"), None)?;
                self.writer
                    .write_all(if ty == DelimiterType::Fence || size.is_some() {
                        b" symmetric=\"true\" stretchy=\"true\""
                    } else {
                        b" symmetric=\"false\" stretchy=\"false\""
                    })?;
                if let Some(size) = size {
                    self.writer.write_all(size.attributes())?;
                }

                self.writer.write_all(b">")?;
                self.write_char(content, negate)?;
                self.set_previous_atom(match ty {
                    DelimiterType::Open => Atom::Open,
                    DelimiterType::Fence => Atom::Punct,
                    DelimiterType::Close => Atom::Close,
                });
                self.writer.write_all(b"</mo>")?;
                if size.is_some() {
                    self.config.compatibility.end_delimiter(&mut self.writer)?;
                }
                Ok(())
            }
            Content::Punctuation(content) => {
                self.open_tag(tag!("mo"), None)?;
                self.write_char(content, negate)?;
                self.set_previous_atom(Atom::Punct);
                self.writer.write_all(b"</mo>")
            }
        }
    }

    fn write_char(&mut self, c: char, negate: bool) -> io::Result<()> {
        let mut buf = [0; 4];
        match c {
            '&' | '<' | '>' | '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {
                write_escaped(&mut self.writer, c.encode_utf8(&mut buf))?
            }
            _ => self.writer.write_all(c.encode_utf8(&mut buf).as_bytes())?,
        }
        if negate {
            self.writer.write_all("\u{0338}".as_bytes())?;
        }
        Ok(())
    }

    pub(super) fn in_row(&self) -> bool {
        !matches!(self.stack.last(), Some(Frame::Operand { .. }))
    }

    pub(super) fn before_function(&mut self) -> io::Result<()> {
        if matches!(
            self.previous_atom,
            Some(Atom::Inner | Atom::Close | Atom::Ord)
        ) {
            self.writer.write_all(b"<mspace width=\"0.1667em\" />")?;
        }
        Ok(())
    }

    pub(super) fn function_application(&mut self) -> io::Result<()> {
        if let Some(atom @ (Atom::Ord | Atom::Inner | Atom::Open | Atom::Op)) = self.next_atom() {
            self.writer.write_all("<mo>\u{2061}</mo>".as_bytes())?;
            if !matches!(atom, Atom::Open) {
                self.writer.write_all(b"<mspace width=\"0.1667em\" />")?;
            }
        }
        Ok(())
    }

    pub(super) fn set_previous_atom(&mut self, atom: Atom) {
        if self.in_row() {
            self.previous_atom = Some(atom);
        }
    }

    fn next_atom(&mut self) -> Option<Atom> {
        let mut index = 0;
        loop {
            let next = self.input.at(index)?;
            index += 1;
            return match next {
                Ok(
                    Event::StateChange(_)
                    | Event::Space { .. }
                    | Event::Visual(Visual::Negation)
                    | Event::Script { .. },
                ) => continue,
                Ok(Event::End | Event::EnvironmentFlow(_)) | Err(_) => None,
                Ok(Event::Visual(_) | Event::Begin(_)) => Some(Atom::Inner),
                Ok(Event::Content(content)) => match content {
                    Content::BinaryOp { .. } => Some(Atom::Bin),
                    Content::LargeOp { .. } => Some(Atom::Op),
                    Content::Relation { .. } => Some(Atom::Rel),
                    Content::Delimiter {
                        ty: DelimiterType::Open,
                        ..
                    } => Some(Atom::Open),
                    Content::Delimiter {
                        ty: DelimiterType::Close,
                        ..
                    } => Some(Atom::Close),
                    Content::Punctuation(_) => Some(Atom::Punct),
                    _ => Some(Atom::Ord),
                },
            };
        }
    }
}
