//! Reader for SCIP indexes (github.com/sourcegraph/scip, `scip.proto`), the format compiler-grade indexers write. Only the
//! fields Footnote uses are decoded; protobuf's wire format is short enough to read by hand, so no protobuf dependency.
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// A parser rule name. An alias, so serde's derive does not read it as text borrowed from the input.
type Rule = &'static str;

/// A stored rule name, back to the `'static` text the parser gives it; a name this build does not know reads as none.
fn rule<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Rule, D::Error> {
    Ok(match String::deserialize(d)?.as_str() {
        "guess_receiver_name" => "guess_receiver_name",
        "propagated_literal" => "propagated_literal",
        "cobol_read" => "cobol_read",
        "cobol_write" => "cobol_write",
        "cobol_redefines" => "cobol_redefines",
        _ => "",
    })
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Occurrence {
    /// `[start_line, start_col, end_line, end_col]`, 0-based (a 3-element SCIP range is one line).
    pub range: [i32; 4],
    pub symbol: String,
    pub roles: i32,
    /// For a definition, the whole item (a function's body); absent on some references.
    pub enclosing: Option<[i32; 4]>,
    /// Parser links only: the rule that made it (`receiver_type`, `guess_member_unique`...), stored for guesses.
    #[serde(deserialize_with = "rule")]
    pub rule: Rule,
}

/// A call the parser could not resolve: where it is, and the project definitions that share its name (`path:line`).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Unresolved {
    pub line: i32,
    pub name: String,
    pub candidates: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Symbol {
    pub symbol: String,
    pub display_name: String,
    pub signature: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Document {
    pub path: String,
    pub occurrences: Vec<Occurrence>,
    pub symbols: Vec<Symbol>,
    pub unresolved: Vec<Unresolved>,
}

/// Role bit for a definition (`SymbolRole.Definition`).
pub const DEFINITION: i32 = 1;
/// Role bit for a write access (`SymbolRole.WriteAccess`).
pub const WRITE_ACCESS: i32 = 4;
/// Role bit for a read access (`SymbolRole.ReadAccess`).
pub const READ_ACCESS: i32 = 8;
/// Footnote's own flag, not SCIP's: a call the parser found inside macro arguments, which rust-analyzer's index leaves out
/// (`assert_eq!(run(), 1)`, #197). Merged into a compiler-graded file, its link stays graded `resolved`.
pub const MACRO_ARG: i32 = 1 << 30;
/// Footnote's own flag: a lower-tier guess (CODE-GRAPH-DESIGN.md, confidence tiers). Stored apart from `refs`, never read by default.
pub const GUESS: i32 = 1 << 29;
/// Footnote's own flag: a test definition (e.g., Rust `#[test]` / `#[cfg(test)]` function), stored as `kind = 'test'`.
pub const TEST: i32 = 1 << 28;
/// Footnote's own flag: a dynamic COBOL call resolved from intra-program literal assignments (#292), stored as `origin = 'propagated_literal'`.
pub const PROPAGATED_LITERAL: i32 = 1 << 27;
/// Bitmask of Footnote-internal role flags reserved for our own parsers and never accepted from external SCIP files.
pub const INTERNAL_ROLES_MASK: i32 = MACRO_ARG | GUESS | TEST | PROPAGATED_LITERAL;

enum Value<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

fn varint(b: &[u8], i: &mut usize) -> Result<u64> {
    let (mut v, mut shift) = (0u64, 0u32);
    loop {
        let Some(&x) = b.get(*i) else {
            bail!("truncated SCIP varint")
        };
        *i = i
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("SCIP varint offset overflow"))?;
        if shift > 63 {
            bail!("SCIP varint too long");
        }
        if shift == 63 && x < 0x80 && x > 1 {
            bail!("SCIP varint overflow");
        }
        v |= u64::from(x & 0x7f) << shift;
        if x < 0x80 {
            return Ok(v);
        }
        shift = shift.saturating_add(7);
    }
}

/// Streams the (field number, value) pairs of one message, in order, without allocating.
/// A malformed message yields one `Err`, then the iterator ends.
struct Fields<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Iterator for Fields<'a> {
    type Item = Result<(u64, Value<'a>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let r = self.step().transpose();
        if matches!(r, Some(Err(_))) {
            self.i = self.b.len();
        }
        r
    }
}

impl<'a> Fields<'a> {
    fn step(&mut self) -> Result<Option<(u64, Value<'a>)>> {
        let (b, i) = (self.b, &mut self.i);
        while *i < b.len() {
            let key = varint(b, i)?;
            let v = match key & 7 {
                0 => Value::Int(varint(b, i)?),
                2 => {
                    let n = usize::try_from(varint(b, i)?)?;
                    let Some(end) = i.checked_add(n) else {
                        bail!("truncated SCIP field")
                    };
                    let Some(s) = b.get(*i..end) else {
                        bail!("truncated SCIP field")
                    };
                    *i = end;
                    Value::Bytes(s)
                }
                1 => {
                    let Some(end) = i.checked_add(8).filter(|&end| end <= b.len()) else {
                        bail!("truncated SCIP fixed64 field")
                    };
                    *i = end;
                    continue;
                }
                5 => {
                    let Some(end) = i.checked_add(4).filter(|&end| end <= b.len()) else {
                        bail!("truncated SCIP fixed32 field")
                    };
                    *i = end;
                    continue;
                }
                w => bail!("unsupported protobuf wire type {w}"),
            };
            return Ok(Some((key >> 3, v)));
        }
        Ok(None)
    }
}

fn fields(b: &[u8]) -> Fields<'_> {
    Fields { b, i: 0 }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// A repeated int32 holding a SCIP range: the first four numbers are kept on the stack, the rest only counted
/// so the "range with N numbers" error stays exact.
#[derive(Default)]
struct Nums {
    n: [i32; 4],
    len: usize,
}

impl Nums {
    fn push(&mut self, x: i32) {
        if let Some(slot) = self.n.get_mut(self.len) {
            *slot = x;
        }
        self.len = self.len.saturating_add(1);
    }

    /// Packed (one bytes field) or not (one varint per field).
    fn add(&mut self, v: &Value) -> Result<()> {
        match v {
            Value::Int(x) => {
                let n = i32::try_from(*x)
                    .map_err(|_| anyhow::anyhow!("SCIP coordinate out of range"))?;
                self.push(n);
            }
            Value::Bytes(b) => {
                let mut i = 0;
                while i < b.len() {
                    let raw = varint(b, &mut i)?;
                    let n = i32::try_from(raw)
                        .map_err(|_| anyhow::anyhow!("SCIP coordinate out of range"))?;
                    self.push(n);
                }
            }
        }
        Ok(())
    }

    fn range(&self) -> Result<[i32; 4]> {
        match (self.len, self.n) {
            (3, [l, c, e, _]) => Ok([l, c, l, e]),
            (4, r) => Ok(r),
            (len, _) => bail!("SCIP range with {len} numbers"),
        }
    }
}

fn occurrence(b: &[u8]) -> Result<Occurrence> {
    let (mut o, mut r, mut enc) = (Occurrence::default(), Nums::default(), Nums::default());
    for f in fields(b) {
        let (f, v) = f?;
        match (f, &v) {
            (1, _) => r.add(&v)?,
            (2, Value::Bytes(s)) => o.symbol = text(s),
            (3, Value::Int(x)) => o.roles = (*x as i32) & !INTERNAL_ROLES_MASK,
            (7, _) => enc.add(&v)?,
            _ => {}
        }
    }
    o.range = r.range()?;
    o.enclosing = (enc.len > 0).then(|| enc.range()).transpose()?;
    Ok(o)
}

fn symbol(b: &[u8]) -> Result<Symbol> {
    let mut s = Symbol::default();
    for f in fields(b) {
        let (f, v) = f?;
        match (f, v) {
            (1, Value::Bytes(x)) => s.symbol = text(x),
            (6, Value::Bytes(x)) => s.display_name = text(x),
            // signature_documentation is a Document; its `text` (field 5) holds the signature.
            (7, Value::Bytes(x)) => {
                for g in fields(x) {
                    let (g, w) = g?;
                    if let (5, Value::Bytes(t)) = (g, w) {
                        s.signature = text(t);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(s)
}

/// The documents of a SCIP `Index` (field 2); metadata and external symbols are not needed.
pub fn read(index: &[u8]) -> Result<Vec<Document>> {
    let max_alloc = index.len().saturating_mul(8).max(256 * 1024);
    let mut used_alloc = 0usize;
    let charge = |used: &mut usize, bytes: usize| -> Result<()> {
        *used = used.saturating_add(bytes);
        if *used > max_alloc {
            bail!("SCIP index exceeds allocation budget");
        }
        Ok(())
    };
    let mut docs = Vec::new();
    for f in fields(index) {
        let (f, v) = f?;
        let (2, Value::Bytes(d)) = (f, v) else {
            continue;
        };
        let mut doc = Document::default();
        for g in fields(d) {
            let (g, w) = g?;
            match (g, w) {
                (1, Value::Bytes(p)) => doc.path = text(p).replace('\\', "/"),
                (2, Value::Bytes(o)) => {
                    let occ = occurrence(o)?;
                    charge(
                        &mut used_alloc,
                        std::mem::size_of::<Occurrence>().saturating_add(occ.symbol.len()),
                    )?;
                    doc.occurrences.push(occ);
                }
                (3, Value::Bytes(s)) => {
                    let sym = symbol(s)?;
                    charge(
                        &mut used_alloc,
                        std::mem::size_of::<Symbol>()
                            .saturating_add(sym.symbol.len())
                            .saturating_add(sym.display_name.len())
                            .saturating_add(sym.signature.len()),
                    )?;
                    doc.symbols.push(sym);
                }
                _ => {}
            }
        }
        charge(
            &mut used_alloc,
            std::mem::size_of::<Document>().saturating_add(doc.path.len()),
        )?;
        docs.push(doc);
    }
    Ok(docs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(n: u8, bytes: &[u8]) -> Vec<u8> {
        let mut v = vec![n << 3 | 2, bytes.len() as u8];
        v.extend_from_slice(bytes);
        v
    }

    #[test]
    fn reads_a_hand_built_index() {
        // Occurrence: packed range [3, 4, 9] (one line), symbol "s", roles 1, packed enclosing [3, 0, 7, 1].
        let mut occ = field(1, &[3, 4, 9]);
        occ.extend(field(2, b"s"));
        occ.extend([3 << 3, 1]);
        occ.extend(field(7, &[3, 0, 7, 1]));
        let mut sym = field(1, b"s");
        sym.extend(field(6, b"main"));
        sym.extend(field(7, &field(5, b"fn main()")));
        let mut doc = field(1, br"src\main.rs");
        doc.extend(field(2, &occ));
        doc.extend(field(3, &sym));
        let docs = read(&field(2, &doc)).unwrap();
        assert_eq!(docs[0].path, "src/main.rs");
        let o = &docs[0].occurrences[0];
        assert_eq!(
            (o.range, o.symbol.as_str(), o.roles, o.enclosing),
            ([3, 4, 3, 9], "s", 1, Some([3, 0, 7, 1]))
        );
        assert_eq!(
            (
                docs[0].symbols[0].display_name.as_str(),
                docs[0].symbols[0].signature.as_str()
            ),
            ("main", "fn main()")
        );
        assert!(
            read(&[0x12, 0x05, 1]).is_err(),
            "truncated input is an error, not a panic"
        );
    }

    fn occ_err(b: &[u8]) -> String {
        read(&field(2, &field(2, b))).unwrap_err().to_string()
    }

    #[test]
    fn decodes_three_and_four_number_ranges_packed_or_not() {
        let one = |occ: &[u8]| read(&field(2, &field(2, occ))).unwrap()[0].occurrences[0].range;
        assert_eq!(one(&field(1, &[1, 2, 5])), [1, 2, 1, 5]);
        assert_eq!(one(&field(1, &[1, 2, 3, 5])), [1, 2, 3, 5]);
        // Unpacked: one varint field per number.
        assert_eq!(one(&[8, 1, 8, 2, 8, 5]), [1, 2, 1, 5]);
        assert_eq!(one(&[8, 1, 8, 2, 8, 3, 8, 5]), [1, 2, 3, 5]);
        // Mixed packed and unpacked pieces of the same repeated field.
        assert_eq!(one(&[8, 1, 10, 2, 2, 3, 8, 9]), [1, 2, 3, 9]);
    }

    #[test]
    fn rejects_wrong_range_lengths_and_malformed_wire() {
        assert_eq!(occ_err(&field(1, &[1, 2])), "SCIP range with 2 numbers");
        assert_eq!(
            occ_err(&field(1, &[1, 2, 3, 4, 5])),
            "SCIP range with 5 numbers"
        );
        assert_eq!(occ_err(&[]), "SCIP range with 0 numbers");
        let enc5 = [field(1, &[1, 2, 3]), field(7, &[1, 2, 3, 4, 5])].concat();
        assert_eq!(occ_err(&enc5), "SCIP range with 5 numbers");
        // Truncated varint (continuation bit set, then end of input).
        assert_eq!(occ_err(&[8, 0x80]), "truncated SCIP varint");
        assert_eq!(occ_err(&field(1, &[0x80])), "truncated SCIP varint");
        // Varint longer than 10 bytes.
        let mut long = vec![8];
        long.extend([0xff; 11]);
        assert_eq!(occ_err(&long), "SCIP varint too long");
        // Wire types 3 and 4 (groups) are unsupported; so is 6 and 7.
        assert_eq!(occ_err(&[3 << 3 | 3]), "unsupported protobuf wire type 3");
        assert_eq!(occ_err(&[1 << 3 | 4]), "unsupported protobuf wire type 4");
        assert_eq!(occ_err(&[1 << 3 | 6]), "unsupported protobuf wire type 6");
        // Length-delimited field longer than the input.
        assert_eq!(occ_err(&[10, 9, 1]), "truncated SCIP field");
    }

    #[test]
    fn skips_fixed_width_fields() {
        let mut occ = vec![2 << 3 | 1, 0, 0, 0, 0, 0, 0, 0, 0, 3 << 3 | 5, 0, 0, 0, 0];
        occ.extend(field(1, &[1, 2, 5]));
        let docs = read(&field(2, &field(2, &occ))).unwrap();
        assert_eq!(docs[0].occurrences[0].range, [1, 2, 1, 5]);
    }

    #[test]
    fn rejects_truncated_fixed_width_fields() {
        // Wire type 1 (fixed64) needs 8 bytes; 7 bytes at EOF must fail closed.
        assert_eq!(
            occ_err(&[2 << 3 | 1, 0, 0, 0, 0, 0, 0, 0]),
            "truncated SCIP fixed64 field"
        );
        // Wire type 5 (fixed32) needs 4 bytes; 3 bytes at EOF must fail closed.
        assert_eq!(
            occ_err(&[3 << 3 | 5, 0, 0, 0]),
            "truncated SCIP fixed32 field"
        );
        // Also at top-level Document/Index message EOF (previously returned Ok(None)).
        assert!(read(&[1 << 3 | 1, 0, 0, 0]).is_err());
        assert!(read(&[1 << 3 | 5, 0, 0]).is_err());
    }

    #[test]
    fn masks_internal_role_bits_from_untrusted_scip() {
        fn encode_varint(mut v: u64) -> Vec<u8> {
            let mut out = Vec::new();
            loop {
                let mut byte = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if v == 0 {
                    break;
                }
            }
            out
        }

        let spoofed = DEFINITION | WRITE_ACCESS | READ_ACCESS | INTERNAL_ROLES_MASK;
        let mut occ = field(1, &[1, 2, 5]);
        occ.extend(field(2, b"s"));
        occ.push(3 << 3);
        occ.extend(encode_varint(spoofed as u32 as u64));

        let docs = read(&field(2, &field(2, &occ))).unwrap();
        let roles = docs[0].occurrences[0].roles;
        assert_eq!(roles, DEFINITION | WRITE_ACCESS | READ_ACCESS);
        assert_eq!(roles & INTERNAL_ROLES_MASK, 0);
    }

    #[test]
    fn varint_rejects_10th_byte_overflow() {
        let mut buf = vec![0x80u8; 9];
        buf.push(0x02);
        let mut i = 0;
        assert!(varint(&buf, &mut i).is_err());
    }

    #[test]
    fn nums_rejects_negative_and_overflow_coordinates() {
        let mut n = Nums::default();
        assert!(n.add(&Value::Int(i32::MAX as u64 + 1)).is_err());
        assert!(n.add(&Value::Int(u64::MAX)).is_err());
    }

    #[test]
    fn read_rejects_empty_record_amplification() {
        let mut payload = Vec::with_capacity(400_000);
        for _ in 0..200_000 {
            payload.extend_from_slice(&[2 << 3 | 2, 0]);
        }
        assert!(read(&payload).is_err());
    }
}
