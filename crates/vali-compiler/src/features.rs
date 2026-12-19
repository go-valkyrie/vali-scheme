//! `cond-expand` (R7RS 4.2.1 and 5.6.1): feature requirements, decided the
//! same way for library declarations, which fetching resolves, and for
//! forms, which the expander does.

use vali_syntax::{Datum, DatumKind};

use crate::Diagnostic;
use crate::expand::{RED_ZONE, STACK_GROWTH};
use crate::library::{self, LibraryName};

type Result<T> = std::result::Result<T, Diagnostic>;

fn error(d: &Datum) -> Diagnostic {
    Diagnostic {
        span: Some(d.span),
        ..Diagnostic::new("cond-expand: expected a feature requirement")
    }
}

/// Every feature identifier: the runtime's own, and the `srfi-N` of the
/// SRFI libraries that ship. `(features)` reports the same list.
pub(crate) fn all() -> &'static [String] {
    static ALL: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    ALL.get_or_init(|| {
        let mut all = vali_runtime::features();
        all.extend(crate::loader::srfi_features());
        all
    })
}

/// A requirement's operator and operands, if it is a list.
fn parts(d: &Datum) -> Option<(&str, &[Datum])> {
    match &d.kind {
        DatumKind::List { items, tail: None } => match items.split_first() {
            Some((
                Datum {
                    kind: DatumKind::Symbol(head),
                    ..
                },
                rest,
            )) => Some((head, rest)),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a clause's requirement is `else`.
pub(crate) fn is_else(requirement: &Datum) -> bool {
    matches!(&requirement.kind, DatumKind::Symbol(s) if s == "else")
}

/// Whether `requirement` holds, `library` saying which libraries are
/// available, or `None` where it cannot tell. `None` if whether it holds
/// depends on one of those.
pub(crate) fn satisfied(
    requirement: &Datum,
    library: &mut dyn FnMut(&LibraryName) -> Option<bool>,
) -> Result<Option<bool>> {
    // Requirements nest as `and`, `or` and `not` do, as deep as the source.
    stacker::maybe_grow(RED_ZONE, STACK_GROWTH, || {
        satisfied_here(requirement, library)
    })
}

fn satisfied_here(
    requirement: &Datum,
    library: &mut dyn FnMut(&LibraryName) -> Option<bool>,
) -> Result<Option<bool>> {
    if let DatumKind::Symbol(name) = &requirement.kind {
        return Ok(Some(all().iter().any(|f| f == name)));
    }
    match parts(requirement).ok_or_else(|| error(requirement))? {
        ("and", rest) => {
            let mut holds = Some(true);
            for r in rest {
                match satisfied(r, library)? {
                    Some(true) => {}
                    Some(false) => return Ok(Some(false)),
                    None => holds = None,
                }
            }
            Ok(holds)
        }
        ("or", rest) => {
            let mut holds = Some(false);
            for r in rest {
                match satisfied(r, library)? {
                    Some(true) => return Ok(Some(true)),
                    Some(false) => {}
                    None => holds = None,
                }
            }
            Ok(holds)
        }
        ("not", [r]) => Ok(satisfied(r, library)?.map(|holds| !holds)),
        ("library", [name]) => Ok(library(&library::library_name(name)?)),
        _ => Err(error(requirement)),
    }
}

/// The libraries `requirement` asks about, so they can be looked for first.
pub(crate) fn libraries(requirement: &Datum, out: &mut Vec<LibraryName>) -> Result<()> {
    stacker::maybe_grow(RED_ZONE, STACK_GROWTH, || libraries_here(requirement, out))
}

fn libraries_here(requirement: &Datum, out: &mut Vec<LibraryName>) -> Result<()> {
    match parts(requirement) {
        Some(("and" | "or" | "not", rest)) => {
            for r in rest {
                libraries(r, out)?;
            }
        }
        Some(("library", [name])) => out.push(library::library_name(name)?),
        _ => {}
    }
    Ok(())
}
