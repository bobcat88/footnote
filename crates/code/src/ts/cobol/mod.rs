//! COBOL: a line scanner, not a grammar (#289). The one tree-sitter COBOL grammar costs about 13 MB of binary and still leaves
//! error nodes on real programs; the facts the graph needs (programs, sections, paragraphs, `PERFORM`, `GO TO`, `CALL 'lit'`)
//! come out of a token pass over the source, so the language adds no binary weight.
//!
//! What is read: fixed format (columns 1-6 and 73 on are dropped, column 7 is the indicator: `*` and `/` comment, `D` debug
//! line, `-` continuation, paragraph and section names start in area A, columns 8-11) and free format (`>>SOURCE FORMAT IS FREE`,
//! or taken from the layout when a file has no directive; a label is then the one-word sentence `NAME.` or `NAME SECTION.`).
//! `EXEC .. END-EXEC` blocks (CICS, SQL, DLI) are skipped, never read, except `EXEC SQL INCLUDE name END-EXEC`, which reads as a
//! `COPY name`. Not read: data items, dynamic `CALL identifier`.
//!
//! Definitions: a program (`PROGRAM-ID`), and each section and paragraph of its procedure division, as flat spans (a label runs
//! to the next one), as a cross-reference listing gives them. Calls: `PERFORM name`, `GO TO name ..` and `CALL 'literal'`. The
//! end of `PERFORM a THRU b` is not linked: a listing records it as a reference, not a call. The linking is `target`, called
//! from `link_calls` (`ts/link.rs`).
//!
//! Copybooks (#290): `COPY name [OF|IN library] [REPLACING ..]` and `EXEC SQL INCLUDE name END-EXEC` are calls to the copybook
//! (qualifier `COPY`, the library in `within`), and a file that is a copybook defines one `type` named by its file stem, so
//! "who includes this copybook" is the callers of that definition and `file_dependents` lists the including files. A name with
//! no file in the project, or with several and no way to tell, stays unresolved: never guessed.

use super::mainframe::{COPYBOOK_SIG, make_copybook_def, stem_ext, unique_idx};
use super::{Call, Def, FileFacts};

mod data;
mod extract;
mod keywords;
mod lex;
mod resolve;
#[cfg(test)]
mod tests;

pub(crate) use data::{FieldRef, FieldRefKind};
pub(in crate::ts) use extract::extract;
pub(crate) use extract::label_kind;
pub(crate) use keywords::{perform_clause, statement_word};
#[allow(unused_imports)] // Preserved crate-level lexer API; exercised by cobol::tests.
pub(crate) use lex::tokens;
pub(crate) use lex::{
    ExecBlock, ExecKind, ExecTok, Kind, Tok, exec_blocks, tokens_and_exec_blocks,
};
pub(in crate::ts) use resolve::{Index, index, target, target_field};

/// What a call qualifier holds for a `CALL 'literal'` (a reserved word, so no program is called that).
pub(super) const CALL: &str = "CALL";

/// What a call qualifier holds for `EXEC CICS LINK|XCTL|START PROGRAM('literal')` (a reserved word, not a program name).
pub(super) const CICS_CALL: &str = "CICS_CALL";

/// What a dynamic COBOL call resolved from intra-program literal assignments holds in `Call.qualifier` (#292).
pub(super) const PROPAGATED_CALL: &str = "PROPAGATED_CALL";

/// What an unresolved dynamic COBOL `CALL var` or `EXEC CICS LINK|XCTL|START PROGRAM(var)` holds in `Call.qualifier` (#292).
pub(super) const DYNAMIC_UNRESOLVED: &str = "DYNAMIC_UNRESOLVED";

/// What a copybook call's qualifier holds (a reserved word, so no program is named that).
pub(super) const COPY: &str = "COPY";

/// The signature prefix that marks a program among the definitions (a label's signature is `NAME.` or `NAME SECTION.`).
pub(crate) const PROGRAM_SIG: &str = "PROGRAM-ID. ";
