#[derive(Clone, Copy)]
struct Tag {
    open: &'static [u8],
    close: &'static [u8],
}

macro_rules! tag {
    ($name:literal) => {
        crate::mathml::Tag {
            open: concat!("<", $name, ">").as_bytes(),
            close: concat!("</", $name, ">").as_bytes(),
        }
    };
}

mod content;
mod table;

use crate::{
    config::{DisplayMode, RenderConfig},
    event::{
        ColorChange, ColorTarget, Content, EnvironmentFlow, Event, Font, Grouping, ScriptPosition,
        ScriptType, StateChange, Style, Visual,
    },
};
use content::{Atom, Lookahead};
use std::io::{self, Write};
use table::Table;

struct MathmlWriter<'a, I: Iterator, W> {
    input: Lookahead<I>,
    writer: W,
    config: RenderConfig<'a>,
    stack: Vec<Frame>,
    state: State,
    previous_atom: Option<Atom>,
}

enum Frame {
    Group {
        parent: State,
        group: Group,
    },
    Operand {
        parent: State,
        element: Element,
        remaining: u8,
    },
}

#[derive(Clone, Copy)]
enum Element {
    Script {
        ty: ScriptType,
        above: bool,
        function: bool,
    },
    Root,
    Fraction,
    SquareRoot,
    SideSet,
    Overline,
    Enclosure,
    DecoratedRow,
}

impl Element {
    fn arity(self) -> u8 {
        match self {
            Self::Script {
                ty: ScriptType::SubSuperscript,
                ..
            } => 3,
            Self::Script { .. } | Self::Root | Self::Fraction => 2,
            Self::SideSet => 5,
            Self::SquareRoot | Self::Enclosure | Self::DecoratedRow | Self::Overline => 1,
        }
    }

    fn tag(self) -> Tag {
        match self {
            Self::Script { ty, above, .. } => script_tag(ty, above),
            Self::Root => tag!("mroot"),
            Self::Fraction => tag!("mfrac"),
            Self::SquareRoot => tag!("msqrt"),
            Self::SideSet => tag!("mmultiscripts"),
            Self::Overline => tag!("mover"),
            Self::Enclosure => tag!("menclose"),
            Self::DecoratedRow => tag!("mrow"),
        }
    }

    fn close(self, w: &mut impl Write) -> io::Result<()> {
        if matches!(self, Self::Overline) {
            w.write_all("<mo stretchy=\"true\" lspace=\"0\" rspace=\"0\">‾</mo>".as_bytes())?;
        }
        w.write_all(self.tag().close)
    }
}

enum Group {
    Row,
    Fenced(Option<char>),
    Table(Table),
}

#[derive(Clone, Copy, Default)]
struct State {
    font: Option<Font>,
    text_color: Option<(u8, u8, u8)>,
    border_color: Option<(u8, u8, u8)>,
    background_color: Option<(u8, u8, u8)>,
    style: Option<Style>,
    display: bool,
}

fn style_attributes(style: Style) -> &'static [u8] {
    match style {
        Style::Display => b" displaystyle=\"true\" scriptlevel=\"0\"",
        Style::Text => b" displaystyle=\"false\" scriptlevel=\"0\"",
        Style::Script => b" displaystyle=\"false\" scriptlevel=\"1\"",
        Style::ScriptScript => b" displaystyle=\"false\" scriptlevel=\"2\"",
    }
}

impl State {
    fn child(self, display: bool) -> Self {
        Self {
            font: self.font,
            display,
            ..Default::default()
        }
    }

    fn apply(&mut self, change: StateChange) {
        match change {
            StateChange::Font(font) => self.font = font,
            StateChange::Style(style) => {
                self.style = Some(style);
                self.display = style == Style::Display;
            }
            StateChange::Color(ColorChange { color, target }) => match target {
                ColorTarget::Text => self.text_color = Some(color),
                ColorTarget::Border => self.border_color = Some(color),
                ColorTarget::Background => self.background_color = Some(color),
            },
        }
    }
}

impl<'a, I, W, E> MathmlWriter<'a, I, W>
where
    I: Iterator<Item = Result<Event<'a>, E>>,
    W: Write,
    E: std::error::Error,
{
    fn new(input: I, writer: W, config: RenderConfig<'a>) -> Self {
        Self {
            input: Lookahead::new(input),
            writer,
            config,
            stack: Vec::new(),
            state: State {
                display: config.display_mode == DisplayMode::Block,
                ..Default::default()
            },
            previous_atom: None,
        }
    }

    fn open_tag(&mut self, tag: Tag, classes: Option<&str>) -> io::Result<()> {
        if classes.is_none()
            && self.state.style.is_none()
            && self.state.text_color.is_none()
            && self.state.border_color.is_none()
            && self.state.background_color.is_none()
        {
            return self.writer.write_all(tag.open);
        }
        self.start_tag(tag, classes)?;
        self.writer.write_all(b">")
    }

    fn start_tag(&mut self, tag: Tag, classes: Option<&str>) -> io::Result<()> {
        self.writer.write_all(&tag.open[..tag.open.len() - 1])?;
        let State {
            text_color,
            border_color,
            background_color,
            style,
            ..
        } = self.state;
        if let Some(style) = style {
            self.writer.write_all(style_attributes(style))?;
        }
        let prefix = |style_written: &mut bool| {
            if !*style_written {
                *style_written = true;
                " style=\""
            } else {
                "; "
            }
        };

        let mut style_written = false;
        if let Some((r, g, b)) = text_color {
            write!(self.writer, " style=\"color: rgb({r} {g} {b})")?;
            style_written = true;
        }
        if let Some((r, g, b)) = border_color {
            write!(
                self.writer,
                "{}border: 0.06em solid rgb({r} {g} {b})",
                prefix(&mut style_written)
            )?;
        }
        if let Some((r, g, b)) = background_color {
            write!(
                self.writer,
                "{}background-color: rgb({r} {g} {b})",
                prefix(&mut style_written)
            )?;
        }
        if style_written {
            self.writer.write_all(b"\"")?;
        }
        if let Some(classes) = classes {
            self.writer.write_all(b" class=\"")?;
            self.writer.write_all(classes.as_bytes())?;
            self.writer.write_all(b"\"")?;
        }
        Ok(())
    }

    fn begin(&mut self, grouping: Grouping) -> io::Result<()> {
        self.previous_atom = None;
        let parent = self.state;
        let group = match grouping {
            Grouping::Normal | Grouping::LeftRight(..) => {
                while let Some(Ok(Event::StateChange(change))) = self.input.peek() {
                    self.state.apply(*change);
                    self.input.next();
                }
                self.open_tag(tag!("mrow"), None)?;
                self.state = self.state.child(self.state.display);
                if let Grouping::LeftRight(open, close) = grouping {
                    self.fence(open)?;
                    self.previous_atom = Some(Atom::Open);
                    Group::Fenced(close)
                } else {
                    Group::Row
                }
            }
            table => {
                let table = match self.input.peek() {
                    Some(Ok(Event::EnvironmentFlow(EnvironmentFlow::TableStart {
                        lines,
                        style,
                    }))) => {
                        let table = Table::open(
                            &mut self.writer,
                            table,
                            lines,
                            *style,
                            self.config.compatibility,
                        )?;
                        self.input.next();
                        table
                    }
                    _ => Table::open(
                        &mut self.writer,
                        table,
                        &[],
                        None,
                        self.config.compatibility,
                    )?,
                };
                self.state = parent.child(table.display);
                Group::Table(table)
            }
        };
        self.stack.push(Frame::Group { parent, group });
        Ok(())
    }

    fn fence(&mut self, symbol: Option<char>) -> io::Result<()> {
        if let Some(c) = symbol {
            self.start_tag(tag!("mo"), None)?;
            self.writer.write_all(b" stretchy=\"true\">")?;
            write_escaped(&mut self.writer, c.encode_utf8(&mut [0; 4]))?;
            self.writer.write_all(b"</mo>")?;
        }
        Ok(())
    }

    fn close_group(&mut self, group: Group, parent: State) -> io::Result<()> {
        self.previous_atom = Some(Atom::Inner);
        self.state = parent;
        match group {
            Group::Row => self.writer.write_all(b"</mrow>"),
            Group::Fenced(close) => {
                self.fence(close)?;
                self.previous_atom = Some(Atom::Close);
                self.writer.write_all(b"</mrow>")
            }
            Group::Table(table) => table.close(&mut self.writer),
        }
    }

    fn visual(&mut self, visual: Visual) -> io::Result<()> {
        if visual == Visual::Negation {
            if let Some(content) = self.input.negated_symbol() {
                self.write_content(content, true)?;
                return self.complete();
            }
        }
        let class = self.config.compatibility.decoration(visual);
        let element = match visual {
            Visual::Root => Element::Root,
            Visual::Fraction(_) => Element::Fraction,
            Visual::SquareRoot => Element::SquareRoot,
            Visual::SideSet => Element::SideSet,
            _ if class.is_some() => Element::DecoratedRow,
            Visual::Overline => Element::Overline,
            Visual::Boxed | Visual::Cancel | Visual::Negation => Element::Enclosure,
        };
        match visual {
            Visual::Fraction(Some(size)) => {
                self.start_tag(element.tag(), class)?;
                write!(self.writer, " linethickness=\"{size}\">")?;
            }
            Visual::Boxed | Visual::Cancel | Visual::Negation if class.is_none() => {
                self.start_tag(element.tag(), None)?;
                self.writer.write_all(if visual == Visual::Boxed {
                    b" notation=\"box\">"
                } else {
                    b" notation=\"updiagonalstrike\">"
                })?;
            }
            _ => self.open_tag(element.tag(), class)?,
        }
        self.start_operands(element);
        Ok(())
    }

    fn start_operands(&mut self, element: Element) {
        self.stack.push(Frame::Operand {
            parent: self.state,
            element,
            remaining: element.arity(),
        });
        self.state = self
            .state
            .child(self.state.display && !matches!(element, Element::Fraction));
    }

    fn script(&mut self, ty: ScriptType, position: ScriptPosition) -> io::Result<()> {
        let above = match position {
            ScriptPosition::Right => false,
            ScriptPosition::AboveBelow => true,
            ScriptPosition::Movable => self.state.display,
        };
        let function = self.in_row()
            && matches!(
                self.input.peek(),
                Some(Ok(Event::Content(Content::Function(_))))
            );
        if function {
            self.before_function()?;
        }
        let element = Element::Script {
            ty,
            above,
            function,
        };
        let class = if above
            && ty == ScriptType::SubSuperscript
            && self.config.display_mode == DisplayMode::Inline
            && matches!(
                self.input.peek(),
                Some(Ok(Event::Content(Content::LargeOp { .. })))
            ) {
            self.config.compatibility.limits_class()
        } else {
            None
        };
        self.open_tag(element.tag(), class)?;
        self.start_operands(element);
        Ok(())
    }

    fn complete(&mut self) -> io::Result<()> {
        while let Some(Frame::Operand {
            parent,
            element,
            remaining,
        }) = self.stack.last_mut()
        {
            *remaining -= 1;
            if *remaining != 0 {
                self.state = parent.child(false);
                if *remaining == 2 && matches!(element, Element::SideSet) {
                    self.writer.write_all(b"<mprescripts/>")?;
                }
                break;
            }
            let function = matches!(element, Element::Script { function: true, .. });
            self.state = *parent;
            element.close(&mut self.writer)?;
            self.stack.pop();
            self.set_previous_atom(Atom::Inner);
            if function {
                self.function_application()?;
            }
        }
        Ok(())
    }

    fn write_event(&mut self, event: Event<'a>, strict: bool) -> io::Result<()> {
        match event {
            Event::Content(c) => self.write_content(c, false)?,
            Event::Begin(group) => return self.begin(group),
            Event::End => match self.stack.pop() {
                Some(Frame::Group { parent, group }) => self.close_group(group, parent)?,
                other => {
                    if let Some(frame) = other {
                        self.stack.push(frame);
                    }
                    return invalid_event(strict);
                }
            },
            Event::Visual(v) => return self.visual(v),
            Event::Script { ty, position } => return self.script(ty, position),
            Event::Space {
                width,
                height,
                depth,
            } => {
                self.writer.write_all(b"<mspace")?;
                if let Some(width) = width {
                    self.config
                        .compatibility
                        .space_width(&mut self.writer, width)?;
                }
                if let Some(height) = height {
                    write!(self.writer, " height=\"{height}\"")?;
                }
                if let Some(depth) = depth {
                    write!(self.writer, " depth=\"{depth}\"")?;
                }
                self.writer.write_all(b" />")?;
            }
            Event::StateChange(change) => {
                self.state.apply(change);
                return Ok(());
            }
            Event::EnvironmentFlow(flow) => {
                let Some(Frame::Group {
                    group: Group::Table(table),
                    parent,
                }) = self.stack.last_mut()
                else {
                    return invalid_event(strict);
                };
                self.state = parent.child(table.display);
                self.previous_atom = None;
                return match flow {
                    EnvironmentFlow::Alignment => table.align(&mut self.writer),
                    EnvironmentFlow::NewLine {
                        spacing,
                        horizontal_lines,
                    } => table.newline(&mut self.writer, spacing, &horizontal_lines),
                    EnvironmentFlow::TableStart { .. } => invalid_event(strict),
                };
            }
        }
        self.complete()
    }

    fn write(mut self, strict: bool) -> io::Result<()> {
        self.writer.write_all(match self.config.display_mode {
            DisplayMode::Inline => b"<math display=\"inline\"",
            DisplayMode::Block => b"<math display=\"block\"",
        })?;
        if self.config.xml {
            self.writer
                .write_all(b" xmlns=\"http://www.w3.org/1998/Math/MathML\"")?;
        }
        self.writer.write_all(b">")?;
        let row =
            self.config.annotation.is_some() || self.config.display_mode == DisplayMode::Block;
        if self.config.annotation.is_some() {
            self.writer.write_all(b"<semantics>")?;
        }
        if row {
            self.writer.write_all(b"<mrow>")?;
        }
        while let Some(item) = self.input.next() {
            match item {
                Ok(event) => self.write_event(event, strict)?,
                Err(_) if strict => return invalid_event(true),
                Err(e) => {
                    let (r, g, b) = self.config.error_color;
                    write!(
                        self.writer,
                        "<merror style=\"border-color: #{r:02x}{g:02x}{b:02x}\"><mtext>"
                    )?;
                    write_escaped(&mut self.writer, &e.to_string())?;
                    self.writer.write_all(b"</mtext></merror>")?;
                    self.complete()?;
                }
            }
        }
        if strict && !self.stack.is_empty() {
            return invalid_event(true);
        }
        while let Some(frame) = self.stack.pop() {
            match frame {
                Frame::Group { parent, group } => self.close_group(group, parent)?,
                Frame::Operand { element, .. } => element.close(&mut self.writer)?,
            }
        }
        if row {
            self.writer.write_all(b"</mrow>")?;
        }
        if let Some(annotation) = self.config.annotation {
            self.writer
                .write_all(b"<annotation encoding=\"application/x-tex\">")?;
            write_escaped(&mut self.writer, annotation)?;
            self.writer.write_all(b"</annotation></semantics>")?;
        }
        self.writer.write_all(b"</math>")
    }
}

fn invalid_event(strict: bool) -> io::Result<()> {
    if strict {
        Err(io::ErrorKind::InvalidData.into())
    } else {
        Ok(())
    }
}

fn script_tag(ty: ScriptType, above_below: bool) -> Tag {
    match (ty, above_below) {
        (ScriptType::Subscript, false) => tag!("msub"),
        (ScriptType::Superscript, false) => tag!("msup"),
        (ScriptType::SubSuperscript, false) => tag!("msubsup"),
        (ScriptType::Subscript, true) => tag!("munder"),
        (ScriptType::Superscript, true) => tag!("mover"),
        (ScriptType::SubSuperscript, true) => tag!("munderover"),
    }
}

pub fn push_mathml<'a, I, E>(
    string: &mut String,
    parser: I,
    config: RenderConfig<'a>,
) -> io::Result<()>
where
    I: Iterator<Item = Result<Event<'a>, E>>,
    E: std::error::Error,
{
    struct Append<'s>(&'s mut String);
    impl Write for Append<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let text = std::str::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData)?;
            self.0.push_str(text);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    write_mathml(Append(string), parser, config)
}

pub fn write_mathml<'a, I, W, E>(writer: W, parser: I, config: RenderConfig<'a>) -> io::Result<()>
where
    I: Iterator<Item = Result<Event<'a>, E>>,
    W: io::Write,
    E: std::error::Error,
{
    MathmlWriter::new(parser, writer, config).write(false)
}

pub fn write_mathml_strict<'a, I, W, E>(
    writer: W,
    parser: I,
    config: RenderConfig<'a>,
) -> io::Result<()>
where
    I: Iterator<Item = Result<Event<'a>, E>>,
    W: io::Write,
    E: std::error::Error,
{
    MathmlWriter::new(parser, writer, config).write(true)
}

fn write_escaped<W: io::Write>(writer: &mut W, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let replacement: &[u8] = match b {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            0..=8 | 11 | 12 | 14..=31 => return Err(io::ErrorKind::InvalidData.into()),
            0xef if matches!(bytes.get(i + 1..i + 3), Some([0xbf, 0xbe | 0xbf])) => {
                return Err(io::ErrorKind::InvalidData.into());
            }
            _ => continue,
        };
        if start < i {
            writer.write_all(&bytes[start..i])?;
        }
        writer.write_all(replacement)?;
        start = i + 1;
    }
    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }
    Ok(())
}
