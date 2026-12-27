use crate::{
    compat::{self, Compatibility},
    event::{ArrayColumn, Dimension, Grouping, Line, Style},
};
use std::io::{self, Write};

pub(super) struct Table {
    kind: Kind,
    layout: bool,
    pub(super) display: bool,
}

enum Kind {
    Array {
        columns: Box<[ArrayColumn]>,
        next: usize,
    },
    Grid {
        limit: u16,
        used: u16,
    },
    Cases {
        left: bool,
        used: bool,
    },
    Equation,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Table {
    pub(super) fn open(
        w: &mut impl Write,
        group: Grouping,
        lines: &[Line],
        style: Option<Style>,
        compat: Compatibility,
    ) -> io::Result<Self> {
        let class = compat.table_class(&group);
        let style = style.or(match group {
            Grouping::Array(_) | Grouping::Cases { .. } | Grouping::Matrix { .. } => None,
            Grouping::SubArray { .. } => Some(Style::Script),
            _ => Some(Style::Display),
        });
        let kind = match group {
            Grouping::Array(columns) => Kind::Array { columns, next: 0 },
            Grouping::Cases { left } => {
                w.write_all(b"<mrow>")?;
                if left {
                    w.write_all(b"<mo stretchy=\"true\">{</mo>")?;
                }
                Kind::Cases { left, used: false }
            }
            Grouping::Equation { .. } => Kind::Equation,
            Grouping::Normal | Grouping::LeftRight(..) => return Err(invalid()),
            other => Kind::Grid {
                limit: match other {
                    Grouping::Align { .. } | Grouping::Aligned | Grouping::Matrix { .. } => {
                        u16::MAX
                    }
                    Grouping::Split => 1,
                    Grouping::Alignat { pairs, .. } | Grouping::Alignedat { pairs } => pairs
                        .checked_mul(2)
                        .and_then(|n| n.checked_sub(1))
                        .ok_or_else(invalid)?,
                    Grouping::Gather { .. }
                    | Grouping::Gathered
                    | Grouping::SubArray { .. }
                    | Grouping::Multline => 0,
                    _ => return Err(invalid()),
                },
                used: 0,
            },
        };
        w.write_all(b"<mtable")?;
        if let Some(style) = style {
            w.write_all(super::style_attributes(style))?;
        }
        if let Some(class) = class {
            write!(w, " class=\"{class}\"")?;
        }
        w.write_all(b"><mtr")?;
        let mut table = Self {
            kind,
            layout: compat.table_layout,
            display: style == Some(Style::Display),
        };
        table.start_row(w, lines)?;
        Ok(table)
    }

    fn start_row(&mut self, w: &mut impl Write, lines: &[Line]) -> io::Result<()> {
        if self.layout {
            compat::horizontal_lines(w, lines)?;
        }
        w.write_all(b">")?;
        match &mut self.kind {
            Kind::Array { next, .. } => *next = 0,
            Kind::Grid { used, .. } => *used = 0,
            Kind::Cases { used, .. } => *used = false,
            Kind::Equation => {}
        }
        self.cell(w)
    }

    fn cell(&mut self, w: &mut impl Write) -> io::Result<()> {
        let Kind::Array { columns, next } = &mut self.kind else {
            return w.write_all(b"<mtd>");
        };
        let first = *next == 0;
        let mut left = None;
        while let Some(ArrayColumn::Separator(line)) = columns.get(*next) {
            *next += 1;
            if self.layout {
                if first && matches!(columns.get(*next), Some(ArrayColumn::Column(_))) {
                    left = Some(*line);
                } else {
                    compat::separator(w, *line, first)?;
                }
            }
        }
        let Some(ArrayColumn::Column(align)) = columns.get(*next) else {
            return Err(invalid());
        };
        *next += 1;
        let right = if let Some(ArrayColumn::Separator(line)) = columns.get(*next) {
            *next += 1;
            Some(*line)
        } else {
            None
        };
        if self.layout {
            compat::cell(w, left, *align, right)
        } else {
            w.write_all(b"<mtd>")
        }
    }

    pub(super) fn align(&mut self, w: &mut impl Write) -> io::Result<()> {
        match &mut self.kind {
            Kind::Grid { limit, used } if *used < *limit => *used += 1,
            Kind::Cases { used, .. } if !*used => *used = true,
            Kind::Array { .. } => {}
            _ => return Err(invalid()),
        }
        w.write_all(b"</mtd>")?;
        self.cell(w)
    }

    fn end_row(&self, w: &mut impl Write) -> io::Result<()> {
        w.write_all(b"</mtd>")?;
        if self.layout {
            if let Kind::Array { columns, next } = &self.kind {
                for col in &columns[*next..] {
                    let ArrayColumn::Separator(line) = col else {
                        break;
                    };
                    compat::separator(w, *line, false)?;
                }
            }
        }
        w.write_all(b"</mtr>")
    }

    pub(super) fn newline(
        &mut self,
        w: &mut impl Write,
        spacing: Option<Dimension>,
        lines: &[Line],
    ) -> io::Result<()> {
        if matches!(self.kind, Kind::Equation) {
            return Ok(());
        }
        self.end_row(w)?;
        if let Some(height) = spacing.filter(|_| self.layout) {
            compat::row_space(w, height)?;
        }
        w.write_all(b"<mtr")?;
        self.start_row(w, lines)
    }

    pub(super) fn close(self, w: &mut impl Write) -> io::Result<()> {
        self.end_row(w)?;
        w.write_all(b"</mtable>")?;
        if let Kind::Cases { left, .. } = self.kind {
            if !left {
                w.write_all(b"<mo stretchy=\"true\">}</mo>")?;
            }
            w.write_all(b"</mrow>")?;
        }
        Ok(())
    }
}
