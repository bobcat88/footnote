pub(crate) fn statement_word(up: &str) -> bool {
    // A scope terminator by name: `END-PROGRAM` and `End-Program` are legal paragraph names (CICS GenApp).
    matches!(
        up,
        "END-ACCEPT"
            | "END-ADD"
            | "END-CALL"
            | "END-COMPUTE"
            | "END-DELETE"
            | "END-DISPLAY"
            | "END-DIVIDE"
            | "END-EVALUATE"
            | "END-EXEC"
            | "END-IF"
            | "END-JSON"
            | "END-MULTIPLY"
            | "END-PERFORM"
            | "END-READ"
            | "END-RECEIVE"
            | "END-RETURN"
            | "END-REWRITE"
            | "END-SEARCH"
            | "END-SEND"
            | "END-START"
            | "END-STRING"
            | "END-SUBTRACT"
            | "END-UNSTRING"
            | "END-WRITE"
            | "END-XML"
    ) || matches!(
        up,
        "EXIT" | "GOBACK" | "CONTINUE" | "DECLARATIVES" | "DIVISION" | "SECTION" | "ELSE" | "STOP"
    )
}

/// Words that follow `PERFORM` without naming a paragraph.
pub(crate) fn perform_clause(up: &str) -> bool {
    matches!(
        up,
        "UNTIL" | "VARYING" | "WITH" | "TEST" | "FOREVER" | "AFTER"
    ) || up.chars().all(|c| c.is_ascii_digit())
}

pub(super) fn is_figurative_or_nonvar(up: &str) -> bool {
    matches!(
        up,
        "SPACE"
            | "SPACES"
            | "ZERO"
            | "ZEROS"
            | "ZEROES"
            | "HIGH-VALUE"
            | "HIGH-VALUES"
            | "LOW-VALUE"
            | "LOW-VALUES"
            | "QUOTE"
            | "QUOTES"
            | "NULL"
            | "NULLS"
            | "ALL"
            | "FUNCTION"
    )
}

pub(super) fn is_move_stop_word(up: &str) -> bool {
    statement_word(up)
        || matches!(
            up,
            "IF" | "THEN"
                | "EVALUATE"
                | "WHEN"
                | "OTHER"
                | "PERFORM"
                | "MOVE"
                | "CALL"
                | "GO"
                | "SET"
                | "EXEC"
                | "ADD"
                | "SUBTRACT"
                | "MULTIPLY"
                | "DIVIDE"
                | "COMPUTE"
                | "INITIALIZE"
                | "DISPLAY"
                | "ACCEPT"
                | "RETURN"
                | "READ"
                | "WRITE"
                | "REWRITE"
                | "DELETE"
                | "START"
                | "OPEN"
                | "CLOSE"
                | "INSPECT"
                | "STRING"
                | "UNSTRING"
                | "SEARCH"
                | "COPY"
                | "REDEFINES"
        )
}

pub(super) fn is_call_keyword(up: &str) -> bool {
    matches!(
        up,
        "PROGRAM"
            | "USING"
            | "RETURNING"
            | "GIVING"
            | "ON"
            | "NOT"
            | "END-CALL"
            | "OVERFLOW"
            | "EXCEPTION"
    )
}

pub(super) fn is_data_clause_keyword(up: &str) -> bool {
    matches!(
        up,
        "PIC"
            | "PICTURE"
            | "REDEFINES"
            | "OCCURS"
            | "VALUE"
            | "VALUES"
            | "USAGE"
            | "COMP"
            | "COMP-1"
            | "COMP-2"
            | "COMP-3"
            | "COMP-4"
            | "COMP-5"
            | "COMPUTATIONAL"
            | "COMPUTATIONAL-1"
            | "COMPUTATIONAL-2"
            | "COMPUTATIONAL-3"
            | "COMPUTATIONAL-4"
            | "COMPUTATIONAL-5"
            | "BINARY"
            | "PACKED-DECIMAL"
            | "DISPLAY"
            | "POINTER"
            | "PROCEDURE-POINTER"
            | "FUNCTION-POINTER"
            | "INDEX"
            | "SIGN"
            | "SYNCHRONIZED"
            | "SYNC"
            | "JUSTIFIED"
            | "JUST"
            | "BLANK"
            | "EXTERNAL"
            | "GLOBAL"
            | "RENAMES"
            | "DEPENDING"
            | "INDEXED"
            | "ASCENDING"
            | "DESCENDING"
            | "KEY"
            | "THRU"
            | "THROUGH"
            | "IS"
            | "ARE"
            | "TIMES"
            | "TO"
            | "ON"
    )
}

pub(super) fn is_number_word(up: &str) -> bool {
    !up.is_empty()
        && up
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-'))
        && up.chars().any(|c| c.is_ascii_digit())
}

pub(super) fn is_non_field_word(up: &str) -> bool {
    is_number_word(up)
        || is_figurative_or_nonvar(up)
        || is_move_stop_word(up)
        || matches!(
            up,
            "AND"
                | "OR"
                | "NOT"
                | "IS"
                | "ARE"
                | "EQUAL"
                | "EQUALS"
                | "GREATER"
                | "LESS"
                | "THAN"
                | "TO"
                | "FROM"
                | "BY"
                | "GIVING"
                | "ROUNDED"
                | "REMAINDER"
                | "INTO"
                | "OF"
                | "IN"
                | "ON"
                | "SIZE"
                | "ERROR"
                | "NUMERIC"
                | "ALPHABETIC"
                | "ALPHABETIC-LOWER"
                | "ALPHABETIC-UPPER"
                | "POSITIVE"
                | "NEGATIVE"
                | "TRUE"
                | "FALSE"
                | "CLASS"
                | "DBCS"
                | "KANJI"
                | "OMITTED"
                | "CORR"
                | "CORRESPONDING"
                | "NEXT"
                | "SENTENCE"
                | "AT"
                | "END"
                | "INVALID"
                | "KEY"
                | "RECORD"
                | "PREVIOUS"
                | "WITH"
                | "NO"
                | "LOCK"
                | "ADVANCING"
                | "BEFORE"
                | "AFTER"
                | "UPON"
        )
}
