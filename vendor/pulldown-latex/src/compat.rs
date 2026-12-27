use crate::event::{ColumnAlignment, Dimension, Grouping, Line, Visual};
use std::io::{self, Write};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Compatibility {
    pub table_layout: bool,
    pub small_operators: bool,
    pub boxes: bool,
    pub strikes: bool,
    pub negative_spacing: bool,
    pub overlines: bool,
    pub bracket_spacing: bool,
    pub wide_check: bool,
    pub wide_tilde: bool,
    pub sized_delimiters: bool,
    pub limit_spacing: bool,
}

impl Compatibility {
    pub const WEB: Self = Self {
        table_layout: true,
        small_operators: true,
        boxes: true,
        strikes: true,
        negative_spacing: true,
        overlines: true,
        bracket_spacing: true,
        wide_check: true,
        wide_tilde: true,
        sized_delimiters: true,
        limit_spacing: true,
    };

    pub(crate) fn space_width(self, w: &mut impl Write, width: Dimension) -> io::Result<()> {
        if self.negative_spacing && width.value < 0. {
            write!(w, " width=\"0em\" style=\"margin-left: {width}\"")
        } else {
            write!(w, " width=\"{width}\"")
        }
    }

    pub(crate) fn operator_class(self, small: bool) -> Option<&'static str> {
        (small && self.small_operators).then_some("small")
    }

    pub(crate) fn accent(self, accent: char, below: bool) -> (Option<&'static str>, bool) {
        match accent {
            'ˇ' if self.wide_check => (Some("math-check"), false),
            '~' if self.wide_tilde => (Some("math-tilde"), false),
            '⎴' | '⎵' | '⏠' | '⏡' if self.bracket_spacing => (Some("math-bracket"), true),
            '⏜' | '⏝' | '⏞' | '⏟' if self.bracket_spacing => (Some("math-overhang"), true),
            '←' | '→' if below && self.bracket_spacing => (Some("math-overhang"), true),
            _ => (None, true),
        }
    }

    pub(crate) fn limits_class(self) -> Option<&'static str> {
        self.limit_spacing.then_some("math-limits")
    }

    pub(crate) fn start_delimiter(self, w: &mut impl Write) -> io::Result<()> {
        if self.sized_delimiters {
            w.write_all(b"<mrow>")?;
        }
        Ok(())
    }

    pub(crate) fn end_delimiter(self, w: &mut impl Write) -> io::Result<()> {
        if self.sized_delimiters {
            w.write_all(b"<mspace/></mrow>")?;
        }
        Ok(())
    }

    pub(crate) fn decoration(self, visual: Visual) -> Option<&'static str> {
        match visual {
            Visual::Overline if self.overlines => Some("math-overline"),
            Visual::Boxed if self.boxes => Some("math-box"),
            Visual::Cancel | Visual::Negation if self.strikes => Some("math-strike"),
            _ => None,
        }
    }

    pub(crate) fn table_class(self, group: &Grouping) -> Option<&'static str> {
        if !self.table_layout {
            return None;
        }
        use ColumnAlignment::*;
        use Grouping::*;
        Some(match group {
            Matrix { alignment: Left } => "menv-arraylike menv-cells-left",
            Matrix { alignment: Right } => "menv-arraylike menv-cells-right",
            Matrix { alignment: Center } | Array(_) => "menv-arraylike",
            Cases { .. } => "menv-cells-left menv-cases",
            Align { eq_numbers: true } => "menv-alignlike menv-align menv-with-eqn",
            Aligned | Align { eq_numbers: false } => "menv-alignlike menv-align",
            Alignat {
                eq_numbers: true, ..
            } => "menv-alignlike menv-with-eqn",
            Alignedat { .. }
            | Alignat {
                eq_numbers: false, ..
            }
            | Split => "menv-alignlike",
            SubArray { alignment: Left } => "menv-cells-left",
            SubArray { alignment: Right } => "menv-cells-right",
            Equation { eq_numbers: true } | Gather { eq_numbers: true } => "menv-with-eqn",
            Multline => "menv-multline",
            _ => return None,
        })
    }
}

pub(crate) fn row_space(w: &mut impl Write, height: Dimension) -> io::Result<()> {
    write!(
        w,
        "<mtr style=\"height: {height}\"><mtd class=\"menv-nonumber\"></mtd></mtr>"
    )
}

pub(crate) fn horizontal_lines(w: &mut impl Write, lines: &[Line]) -> io::Result<()> {
    for (i, line) in lines.iter().enumerate() {
        if i != 0 {
            w.write_all(b"><mtd class=\"menv-nonumber\"></mtd></mtr><mtr")?;
        }
        w.write_all(match line {
            Line::Solid => b" class=\"menv-hline\"",
            Line::Dashed => b" class=\"menv-hdashline\"",
        })?;
    }
    Ok(())
}

pub(crate) fn cell(
    w: &mut impl Write,
    left: Option<Line>,
    align: ColumnAlignment,
    right: Option<Line>,
) -> io::Result<()> {
    if left.is_none() && right.is_none() && align == ColumnAlignment::Center {
        return w.write_all(b"<mtd>");
    }
    w.write_all(b"<mtd class=\"")?;
    if let Some(line) = left {
        w.write_all(match line {
            Line::Solid => b"menv-left-solid",
            Line::Dashed => b"menv-left-dashed",
        })?;
    }
    if align != ColumnAlignment::Center {
        if left.is_some() {
            w.write_all(b" ")?;
        }
        w.write_all(if align == ColumnAlignment::Left {
            b"cell-left"
        } else {
            b"cell-right"
        })?;
    }
    if let Some(line) = right {
        if left.is_some() || align != ColumnAlignment::Center {
            w.write_all(b" ")?;
        }
        w.write_all(match line {
            Line::Solid => b"menv-right-solid",
            Line::Dashed => b"menv-right-dashed",
        })?;
    }
    w.write_all(b"\">")
}

pub(crate) fn separator(w: &mut impl Write, line: Line, left: bool) -> io::Result<()> {
    w.write_all(match (left, line) {
        (true, Line::Solid) => b"<mtd class=\"menv-left-solid menv-border-only\"></mtd>",
        (true, Line::Dashed) => b"<mtd class=\"menv-left-dashed menv-border-only\"></mtd>",
        (false, Line::Solid) => b"<mtd class=\"menv-right-solid menv-border-only\"></mtd>",
        (false, Line::Dashed) => b"<mtd class=\"menv-right-dashed menv-border-only\"></mtd>",
    })
}
