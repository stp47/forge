mod environments;
pub mod error;
mod lex;
mod macros;
mod primitives;
mod state;
pub mod storage;
mod symbols;
mod tables;

use std::ops::Range;

use macros::{Expansion, MacroContext};

use crate::event::{Event, Grouping, ScriptType};

use self::{state::ParserState, storage::Storage};

pub(crate) use error::{ErrorKind, InnerResult, ParserError};

const MAX_EXPANSION_DEPTH: usize = 64;
const MAX_EXPANSION_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub struct Parser<'store> {
    instruction_stack: Vec<Instruction<'store>>,

    macro_context: MacroContext<'store>,

    storage: &'store bumpalo::Bump,

    span_stack: SpanStack<'store>,
}

impl<'store> Parser<'store> {
    pub fn new<'input>(input: &'input str, storage: &'store Storage) -> Self
    where
        'input: 'store,
    {
        let mut instruction_stack = Vec::with_capacity(8);
        instruction_stack.push(Instruction::SubGroup {
            content: input,
            allowed_alignment_count: None,
        });
        Self {
            instruction_stack,
            macro_context: MacroContext::default(),
            storage: &storage.0,
            span_stack: SpanStack::from_input(input),
        }
    }
}

impl<'store> Iterator for Parser<'store> {
    type Item = Result<Event<'store>, ParserError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let stack = &mut self.instruction_stack;
            let start = stack.len().checked_sub(1)?;
            let (mut content, mut alignment) = match &mut stack[start] {
                Instruction::Event(_) => {
                    let Instruction::Event(event) = stack.pop()? else {
                        unreachable!()
                    };
                    return Some(Ok(event));
                }
                Instruction::SubGroup {
                    content,
                    allowed_alignment_count,
                } => (*content, allowed_alignment_count.take()),
            };
            if content.is_empty() {
                self.macro_context.restore(start);
                stack.pop();
                continue;
            }
            self.macro_context.scope = start;
            let mut parser = InnerParser {
                content,
                buffer: stack,
                state: ParserState {
                    allowed_alignment_count: alignment.as_mut(),
                    ..Default::default()
                },
                macro_context: &mut self.macro_context,
                storage: self.storage,
                span_stack: &mut self.span_stack,
                argument_depth: 0,
            };
            let result = parser.parse();
            content = parser.content;
            stack[start] = Instruction::SubGroup {
                content,
                allowed_alignment_count: alignment,
            };
            match result {
                Err(error) => {
                    stack.truncate(start + 1);
                    return Some(Err(ParserError::new(
                        error,
                        content.as_ptr(),
                        &mut self.span_stack,
                    )));
                }
                Ok(script) => {
                    let pending = &mut stack[start + 1..];
                    if pending.len() > 1 {
                        pending.reverse();
                    }
                    if let Some(script) = script {
                        return Some(Ok(script));
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
struct InnerParser<'b, 'store> {
    content: &'store str,
    buffer: &'b mut Vec<Instruction<'store>>,
    argument_depth: u8,
    state: ParserState<'b>,
    macro_context: &'b mut MacroContext<'store>,
    storage: &'store bumpalo::Bump,
    span_stack: &'b mut SpanStack<'store>,
}

impl<'b, 'store> InnerParser<'b, 'store> {
    fn handle_argument(&mut self, argument: Argument<'store>) -> InnerResult<()> {
        match argument {
            Argument::Token(Token::ControlSequence(source))
                if self.macro_context.contains(&source[1..]) =>
            {
                self.handle_argument(Argument::Group(source))?;
            }
            Argument::Token(token) => {
                if self.argument_depth == 64 {
                    return Err(ErrorKind::ArgumentDepth);
                }
                self.argument_depth += 1;
                let result = match token {
                    Token::ControlSequence(source) => {
                        let outer = std::mem::take(&mut self.state);
                        let result = self.handle_primitive(&source[1..]);
                        let inner = std::mem::replace(&mut self.state, outer);
                        result.and(if inner.skip_scripts {
                            Err(ErrorKind::Argument)
                        } else {
                            Ok(())
                        })
                    }
                    Token::Character(c) => self.handle_char_token(c),
                };
                self.argument_depth -= 1;
                result?;
            }
            Argument::Group(group) => {
                self.buffer.extend([
                    Instruction::Event(Event::Begin(Grouping::Normal)),
                    Instruction::SubGroup {
                        content: group,
                        allowed_alignment_count: None,
                    },
                    Instruction::Event(Event::End),
                ]);
            }
        }
        Ok(())
    }

    fn parse(&mut self) -> InnerResult<Option<Event<'store>>> {
        loop {
            self.content = lex::skip_trivia(self.content);
            let original_content = self.content;
            let token = match lex::next_token(&mut self.content) {
                Ok(token) => token,
                Err(ErrorKind::Token) => return Ok(None),
                Err(e) => return Err(e),
            };
            match token {
                Token::ControlSequence(source) => {
                    let cs = &source[1..];
                    match self.macro_context.resolve(
                        cs,
                        self.content,
                        self.storage,
                        MAX_EXPANSION_BYTES - self.span_stack.total_expansion_bytes,
                        || self.span_stack.has_capacity(original_content),
                    )? {
                        Expansion::Primitive(name) => self.handle_primitive(name)?,
                        Expansion::Text(new_content, consumed) => {
                            self.span_stack.total_expansion_bytes += new_content.len();
                            let call_len = original_content.len() - self.content.len() + consumed;
                            self.span_stack.add(new_content, original_content, call_len);
                            self.content = new_content;
                            continue;
                        }
                    }
                }
                Token::Character(c) => self.handle_char_token(c)?,
            }

            break;
        }
        if self.state.skip_scripts {
            return Ok(None);
        }

        if self.state.allow_script_modifiers {
            lex::limit_modifiers(&mut self.content, &mut self.state.script_position);
        }
        let start = self.buffer.len();
        let mut sub = false;
        let mut sup = false;
        loop {
            self.content = lex::skip_trivia(self.content);
            let Some(&mark) = self.content.as_bytes().first() else {
                break;
            };
            match mark {
                b'_' if sub => return Err(ErrorKind::DoubleSubscript),
                b'^' | b'\'' if sup => return Err(ErrorKind::DoubleSuperscript),
                b'_' => sub = true,
                b'^' | b'\'' => sup = true,
                _ => break,
            }
            let mid = self.buffer.len();
            if mark == b'\'' {
                self.primes()?;
            } else {
                self.content = &self.content[1..];
                let arg = lex::argument(&mut self.content)?;
                self.handle_argument(arg)?;
            }
            if mark == b'_' && sup {
                self.buffer[start..].rotate_left(mid - start);
            }
        }
        let ty = match (sub, sup) {
            (false, false) => return Ok(None),
            (true, false) => ScriptType::Subscript,
            (false, true) => ScriptType::Superscript,
            (true, true) => ScriptType::SubSuperscript,
        };
        Ok(Some(Event::Script {
            ty,
            position: self.state.script_position,
        }))
    }

    fn primes(&mut self) -> InnerResult<()> {
        let mut count = 0;
        while let Some(rest) = self.content.strip_prefix('\'') {
            count += 1;
            self.content = lex::skip_trivia(rest);
        }
        let extra = self.content.strip_prefix('^');
        let grouped = count > 1 || extra.is_some();
        if grouped {
            self.buffer
                .push(Instruction::Event(Event::Begin(Grouping::Normal)));
        }
        for _ in 0..count {
            self.buffer.push(Instruction::Event(symbols::ordinary('′')));
        }
        if let Some(mut rest) = extra {
            let arg = lex::argument(&mut rest)?;
            self.content = rest;
            self.handle_argument(arg)?;
        }
        if grouped {
            self.buffer.push(Instruction::Event(Event::End));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Token<'a> {
    ControlSequence(&'a str),
    Character(CharToken<'a>),
}

impl<'a> Token<'a> {
    fn source(self) -> &'a str {
        match self {
            Self::Character(c) => c.first(),
            Self::ControlSequence(source) => source,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CharToken<'a> {
    char: &'a str,
}

impl<'a> CharToken<'a> {
    fn from_str(s: &'a str) -> Self {
        debug_assert!(
            s.chars().next().is_some(),
            "CharToken must be constructed from a non-empty string"
        );
        Self { char: s }
    }

    fn first(self) -> &'a str {
        &self.char[..char::from(self).len_utf8()]
    }

    fn as_str(&self) -> &'a str {
        self.char
    }
}

impl From<CharToken<'_>> for char {
    fn from(token: CharToken) -> char {
        token.char.chars().next().unwrap()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Argument<'a> {
    Token(Token<'a>),
    Group(&'a str),
}

#[derive(Debug, Clone)]
enum Instruction<'a> {
    Event(Event<'a>),

    SubGroup {
        content: &'a str,
        allowed_alignment_count: Option<AlignmentCount>,
    },
}

#[derive(Debug, Clone)]
struct AlignmentCount {
    count: u16,
    max: u16,
}

impl AlignmentCount {
    fn new(max: u16) -> Self {
        Self { count: 0, max }
    }

    fn reset(&mut self) {
        self.count = 0;
    }

    fn increment(&mut self) {
        self.count += 1;
    }

    fn can_increment(&self) -> bool {
        self.count < self.max
    }
}

#[derive(Debug, Clone)]
struct SpanStack<'store> {
    input: &'store str,

    expansions: Vec<ExpansionSpan<'store>>,

    total_expansion_bytes: usize,
}

impl<'store> SpanStack<'store> {
    fn from_input(input: &'store str) -> Self {
        Self {
            input,
            expansions: Vec::new(),
            total_expansion_bytes: 0,
        }
    }

    fn has_capacity(&mut self, call_site: &str) -> bool {
        if self.expansions.len() < MAX_EXPANSION_DEPTH {
            return true;
        }
        let mut offset = self.reach_original_call_site(call_site.as_ptr());
        let mut depth = 0;
        for expansion in self.expansions.iter().rev() {
            if let Some(tail) = offset.checked_sub(expansion.expansion_length) {
                offset = expansion.call_site_in_origin.end + tail;
            } else {
                depth += 1;
                if depth == MAX_EXPANSION_DEPTH {
                    return false;
                }
                offset = expansion.call_site_in_origin.start;
            }
        }
        true
    }

    fn add(&mut self, full_expansion: &'store str, call_site: &str, call_site_length: usize) {
        let call_site_start = self.reach_original_call_site(call_site.as_ptr());
        let expansion_length = full_expansion.len() - (call_site.len() - call_site_length);

        self.expansions.push(ExpansionSpan {
            full_expansion,
            expansion_length,
            call_site_in_origin: call_site_start..call_site_start + call_site_length,
        });
    }

    fn reach_original_call_site(&mut self, substr_start: *const u8) -> usize {
        let ptr_val = substr_start as isize;

        while let Some(expansion) = self.expansions.last() {
            let expansion_ptr = expansion.full_expansion.as_ptr() as isize;

            if ptr_val >= expansion_ptr
                && ptr_val <= expansion_ptr + expansion.full_expansion.len() as isize
            {
                return (ptr_val - expansion_ptr) as usize;
            }
            self.expansions.pop();
        }
        let input_start = self.input.as_ptr() as isize;

        assert!(ptr_val >= input_start && ptr_val <= input_start + self.input.len() as isize);
        (ptr_val - input_start) as usize
    }
}

#[derive(Debug, Clone)]
struct ExpansionSpan<'a> {
    full_expansion: &'a str,

    expansion_length: usize,

    call_site_in_origin: Range<usize>,
}

#[cfg(test)]
mod tests;
