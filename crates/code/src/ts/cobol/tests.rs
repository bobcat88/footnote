use super::*;

fn scan(src: &str, ext: &str) -> FileFacts {
    let mut f = FileFacts::default();
    extract(src.as_bytes(), &format!("src/demo.{ext}"), &mut f);
    f
}

/// The program, section and paragraph definitions (the copybook definition of a file is `copybook_def`).
fn names(f: &FileFacts) -> Vec<String> {
    f.defs
        .iter()
        .filter(|d| !d.signature.starts_with(COPYBOOK_SIG) && d.kind != "value")
        .map(|d| d.name.clone())
        .collect()
}

fn calls(f: &FileFacts) -> Vec<(String, i32)> {
    f.calls
        .iter()
        .map(|c| (c.name.clone(), c.range[0] + 1))
        .collect()
}

#[test]
fn fixed_format_ignores_sequence_numbers_and_comment_lines() {
    let src = "\
000100 IDENTIFICATION DIVISION.                                         00010000
000200 PROGRAM-ID.    DEMO.
000300 PROCEDURE DIVISION.
000400* PERFORM GHOST.
000500/ GO TO GHOST.
000600     PERFORM MAIN-PARA.                                           PERFORM GHOST
000700     STOP RUN.
000800 MAIN-PARA.
000900     DISPLAY 'X'.
";
    let f = scan(src, "cbl");
    assert_eq!(names(&f), ["DEMO", "MAIN-PARA"]);
    assert_eq!(calls(&f), [("MAIN-PARA".to_string(), 6)]);
    assert_eq!(f.calls[0].qualifier, "DEMO");
}

#[test]
fn sections_paragraphs_and_flat_spans() {
    let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION USING A B.
       MAIN SECTION 50.
       START-IT.
           PERFORM WORK THRU WORK-EXIT.
           GO TO FINISH.
       WORK.
           EXIT.
       WORK-EXIT.
           EXIT.
       FINISH.
           GOBACK.
       End-Program.
           END-IF.
";
    let f = scan(src, "CBL");
    assert_eq!(
        names(&f),
        [
            "DEMO",
            "MAIN",
            "START-IT",
            "WORK",
            "WORK-EXIT",
            "FINISH",
            "End-Program"
        ]
    );
    // `THRU`'s end is no call; `EXIT.` and `GOBACK.` are statements.
    assert_eq!(calls(&f), [("WORK".into(), 6), ("FINISH".into(), 7)]);
    let span = |n: &str| f.defs.iter().find(|d| d.name == n).unwrap().span;
    assert_eq!((span("START-IT")[0], span("START-IT")[2]), (4, 6));
    assert_eq!(span("DEMO")[0], 1);
    assert_eq!(f.defs[0].signature, "PROGRAM-ID. DEMO");
    assert_eq!(f.defs[1].signature, "MAIN SECTION.");
}

#[test]
fn perform_clauses_and_inline_bodies_are_not_calls() {
    let src = "\
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN.
           PERFORM UNTIL DONE = 'Y'
               PERFORM STEP
           END-PERFORM
           PERFORM VARYING I FROM 1 BY 1 UNTIL I > 3
               DISPLAY I
           END-PERFORM
           PERFORM 3 TIMES
               DISPLAY 'x'
           END-PERFORM
           PERFORM N TIMES
           PERFORM
               DISPLAY 'y'
           END-PERFORM
           PERFORM STEP UNTIL DONE = 'Y'
           PERFORM N.
       STEP.
           EXIT.
       N.
           EXIT.
";
    let f = scan(src, "cbl");
    assert_eq!(
        calls(&f),
        [
            ("STEP".to_string(), 5),
            ("STEP".into(), 17),
            ("N".into(), 18)
        ]
    );
}

#[test]
fn go_to_depending_lists_every_target() {
    let src = "\
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN.
           GO TO A B C DEPENDING ON IDX.
           GO TO A.
       A.
           EXIT.
       B.
           EXIT.
       C.
           EXIT.
";
    let f = scan(src, "cbl");
    let got: Vec<&str> = f.calls.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(got, ["A", "B", "C", "A"]);
}

#[test]
fn go_to_takes_no_label_from_the_statements_after_it() {
    let src = "       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN.
           IF X
               GO TO A
           END-IF
           PERFORM B THRU B-EXIT
           GO TO A
           IF Y GO TO B ELSE GO TO A.
           GO TO B
       A.
           EXIT.
       B.
           EXIT.
       B-EXIT.
           EXIT.
";
    let f = scan(src, "cbl");
    assert_eq!(
        calls(&f),
        [
            ("A".to_string(), 5),
            ("B".into(), 7),
            ("A".into(), 8),
            ("B".into(), 9),
            ("A".into(), 9),
            ("B".into(), 10)
        ]
    );
}

#[test]
fn call_literal_is_a_call_and_dynamic_identifier_is_tagged_unresolved() {
    let src = "\
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
           CALL 'Sub-Prog' USING X.
           CALL \"OTHER\".
           CALL WS-NAME USING X.
";
    let f = scan(src, "cbl");
    assert_eq!(
        f.calls
            .iter()
            .map(|c| (c.name.as_str(), c.qualifier.as_str()))
            .collect::<Vec<_>>(),
        [
            ("SUB-PROG", "CALL"),
            ("OTHER", "CALL"),
            ("dynamic:WS-NAME", DYNAMIC_UNRESOLVED),
        ]
    );
}

#[test]
fn exec_blocks_are_skipped_and_not_parsed() {
    let src = "\
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN.
           EXEC CICS LINK PROGRAM('GHOST')
                PERFORM GHOST
           END-EXEC.
           EXEC SQL
              CALL 'GHOST2'
           END-EXEC
           PERFORM REAL.
       REAL.
           EXIT.
";
    let f = scan(src, "cbl");
    assert_eq!(
        calls(&f),
        [("GHOST".to_string(), 4), ("REAL".to_string(), 10)]
    );
    assert_eq!(f.calls[0].qualifier, CICS_CALL);
}

#[test]
fn exec_cics_link_xctl_start_extracts_program_literals() {
    let src = "       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN.
           EXEC CICS LINK PROGRAM('LGSTSQ') COMMAREA(X) END-EXEC.
           EXEC CICS XCTL PROGRAM ('CoAdm01c') END-EXEC.
           EXEC CICS START TRANSID('TRN1') PROGRAM(\"NEXTPGM\") END-EXEC.
           EXEC CICS LINK PROGRAM(WS-DYN) END-EXEC.
           EXEC CICS SEND MAP('M1') END-EXEC.
";
    let f = scan(src, "cbl");
    assert_eq!(
        f.calls
            .iter()
            .map(|c| (c.name.as_str(), c.qualifier.as_str(), c.range[0] + 1))
            .collect::<Vec<_>>(),
        [
            ("LGSTSQ", CICS_CALL, 4),
            ("COADM01C", CICS_CALL, 5),
            ("NEXTPGM", CICS_CALL, 6),
            ("dynamic:WS-DYN", DYNAMIC_UNRESOLVED, 7),
        ]
    );
}

#[test]
fn dynamic_calls_resolve_from_data_value_and_move_propagation() {
    let src = "       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       05  LIT-MENU PIC X(8)
           VALUE 'COMEN01C'.
       77  WS-CICS  PIC X(8) VALUE 'LGACVS01'.
       01  WS-NEXT  PIC X(8).
       01  WS-OTHER PIC X(8).
       01  WS-FLAG  PIC X VALUE 'N'.
           88 FLAG-OK VALUE 'OKPGM'.
       PROCEDURE DIVISION.
       MAIN.
           EXEC CICS XCTL PROGRAM(WS-NEXT) END-EXEC.
           EXEC CICS LINK PROGRAM(WS-CICS) END-EXEC.
           CALL WS-OTHER USING X.
           CALL TBL(WS-IDX) USING X.
           GOBACK.
       ROUTING.
           MOVE LIT-MENU TO WS-NEXT.
           MOVE 'COSGN00C' TO WS-NEXT WS-OTHER.
           MOVE SPACES TO WS-NEXT.
";
    let f = scan(src, "cbl");
    assert_eq!(
        f.calls
            .iter()
            .map(|c| (c.name.as_str(), c.qualifier.as_str(), c.range[0] + 1))
            .collect::<Vec<_>>(),
        [
            ("COMEN01C", PROPAGATED_CALL, 14),
            ("COSGN00C", PROPAGATED_CALL, 14),
            ("LGACVS01", PROPAGATED_CALL, 15),
            ("COSGN00C", PROPAGATED_CALL, 16),
            ("dynamic:TBL(WS-IDX)", DYNAMIC_UNRESOLVED, 17),
        ]
    );
}

#[test]
fn free_format_labels_are_one_word_sentences() {
    let src = "\
>>SOURCE FORMAT IS FREE
identification division.
program-id. demo.
procedure division.
main-para.
    perform helper *> not a ghost: PERFORM GHOST
    goback.
helper section.
    exit.
";
    let f = scan(src, "cob");
    assert_eq!(names(&f), ["DEMO", "main-para", "helper"]);
    assert_eq!(calls(&f), [("helper".to_string(), 6)]);
}

#[test]
fn free_format_is_found_from_the_layout() {
    let src = "\
IDENTIFICATION DIVISION.
PROGRAM-ID. DEMO.
PROCEDURE DIVISION.
MAIN-PARA.
    PERFORM HELPER.
    STOP RUN.
HELPER.
    DISPLAY 'x'.
";
    let f = scan(src, "cbl");
    assert_eq!(names(&f), ["DEMO", "MAIN-PARA", "HELPER"]);
    assert_eq!(calls(&f), [("HELPER".to_string(), 5)]);
}

#[test]
fn continued_literal_and_two_programs_in_a_file() {
    let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. OUTER.
       PROCEDURE DIVISION.
       MAIN.
           CALL 'AB
      -    'CD'.
           PERFORM SHARED.
       SHARED.
           EXIT.
       END PROGRAM OUTER.
       IDENTIFICATION DIVISION.
       PROGRAM-ID. ABCD.
       PROCEDURE DIVISION.
       SHARED.
           EXIT.
       END PROGRAM ABCD.
";
    let f = scan(src, "cbl");
    assert_eq!(names(&f), ["OUTER", "MAIN", "SHARED", "ABCD", "SHARED"]);
    assert_eq!(
        f.calls
            .iter()
            .map(|c| (c.name.as_str(), c.qualifier.as_str()))
            .collect::<Vec<_>>(),
        [("ABCD", "CALL"), ("SHARED", "OUTER")]
    );
}

#[test]
fn procedure_copybook_gives_labels_and_data_copybook_none() {
    let proc = "      * date checks\n       EDIT-DATE.\n           EXIT.\n       EDIT-DATE-EXIT.\n           EXIT.\n";
    assert_eq!(names(&scan(proc, "CPY")), ["EDIT-DATE", "EDIT-DATE-EXIT"]);
    let data = "       01  WS-REC.\n           05 A PIC X.\n";
    let d = scan(data, "cpy");
    assert!(names(&d).is_empty());
    // The file stands for a copybook by its stem, whatever its case.
    let cb: Vec<&Def> = d.defs.iter().filter(|x| x.kind == "type").collect();
    assert_eq!(cb.len(), 1);
    assert_eq!(cb[0].name, "demo");
    let items: Vec<&str> = d
        .defs
        .iter()
        .filter(|x| x.kind == "value")
        .map(|x| x.name.as_str())
        .collect();
    assert_eq!(items, ["WS-REC", "A"]);
}

/// (name, qualifier, library, line) of each copybook call.
fn copies(f: &FileFacts) -> Vec<(String, String, Vec<String>, i32)> {
    f.calls
        .iter()
        .filter(|c| c.qualifier == COPY)
        .map(|c| {
            (
                c.name.clone(),
                c.qualifier.clone(),
                c.within.clone(),
                c.range[0] + 1,
            )
        })
        .collect()
}

fn copy_names(f: &FileFacts) -> Vec<String> {
    copies(f).into_iter().map(|c| c.0).collect()
}

#[test]
fn copy_forms_name_a_copybook_with_library_quotes_and_replacing_ignored() {
    let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       COPY CUSTREC.
       COPY ACCTREC OF MYLIB.
       COPY 'QUOTED' IN \"lib2\".
       COPY \"DQUOTE\".
       COPY Mixed-Case
           REPLACING ==:TAG:== BY ==WS==
                     ==COPY INNER== BY ==X==.
       COPY AFTERREP.
       01  COPYRIGHT PIC X.
      * COPY COMMENTED.
       PROCEDURE DIVISION.
       MAIN-PARA.
           PERFORM MAIN-PARA.
";
    let f = scan(src, "cbl");
    assert_eq!(
        copies(&f),
        [
            ("CUSTREC".to_string(), "COPY".to_string(), vec![], 5),
            ("ACCTREC".into(), "COPY".into(), vec!["MYLIB".into()], 6),
            ("QUOTED".into(), "COPY".into(), vec!["LIB2".into()], 7),
            ("DQUOTE".into(), "COPY".into(), vec![], 8),
            ("Mixed-Case".into(), "COPY".into(), vec![], 9),
            ("AFTERREP".into(), "COPY".into(), vec![], 12),
        ]
    );
    // The words of a `REPLACING` text are no statements, and a copy does not disturb the labels and calls around it.
    assert_eq!(names(&f), ["DEMO", "MAIN-PARA"]);
    assert_eq!(calls(&f).len(), 7);
    assert_eq!(f.calls.iter().filter(|c| c.qualifier == "DEMO").count(), 1);
}

#[test]
fn exec_sql_include_is_a_copy_and_other_exec_blocks_are_not() {
    let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
           EXEC SQL INCLUDE SQLCA END-EXEC.
           EXEC SQL
               INCLUDE lgpolicy
           END-EXEC.
           EXEC SQL DECLARE C1 CURSOR FOR SELECT A FROM T END-EXEC.
           EXEC CICS INCLUDE NOTSQL END-EXEC.
           EXEC SQL INCLUDE A B END-EXEC.
       PROCEDURE DIVISION.
       MAIN-PARA.
           EXEC SQL SELECT 1 INTO :X FROM SYSIBM.SYSDUMMY1 END-EXEC.
           PERFORM MAIN-PARA.
";
    let f = scan(src, "cbl");
    assert_eq!(
        copies(&f)
            .into_iter()
            .map(|c| (c.0, c.3))
            .collect::<Vec<_>>(),
        [("SQLCA".to_string(), 5), ("lgpolicy".into(), 7)]
    );
    assert_eq!(names(&f), ["DEMO", "MAIN-PARA"]);
}

#[test]
fn copy_in_free_format_and_in_a_procedure_copybook() {
    let free = ">>SOURCE FORMAT IS FREE\nidentification division.\nprogram-id. DEMO.\ndata division.\nworking-storage section.\ncopy custrec.\ncopy \"acct\" of lib.\n";
    assert_eq!(copy_names(&scan(free, "cbl")), ["custrec", "acct"]);
    // A procedure copybook that copies another one.
    let proc =
        "       EDIT-DATE.\n           COPY EDITBODY.\n       EDIT-DATE-EXIT.\n           EXIT.\n";
    let f = scan(proc, "cpy");
    assert_eq!(copy_names(&f), ["EDITBODY"]);
    assert_eq!(names(&f), ["EDIT-DATE", "EDIT-DATE-EXIT"]);
}

#[test]
fn a_program_file_defines_a_copybook_only_when_it_has_no_program() {
    let with_prog = scan("       PROGRAM-ID. DEMO.\n", "cbl");
    assert!(
        with_prog
            .defs
            .iter()
            .all(|d| !d.signature.starts_with(COPYBOOK_SIG))
    );
    let fragment = scan("           MOVE 1 TO X.\n", "cob");
    assert!(fragment.defs.iter().any(|d| d.signature == "COPYBOOK demo"));
}

#[test]
fn data_division_extracts_items_metadata_redefines_and_ignores_filler() {
    let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DATADEMO.
       DATA DIVISION.
       FILE SECTION.
       FD  IN-FILE.
       01  IN-REC.
           05 IN-KEY          PIC X(10).
           05 FILLER          PIC X(70).
       WORKING-STORAGE SECTION.
       77  WS-TOTAL           PIC S9(7)V99 VALUE ZEROS.
       01  WS-RAW             PIC X(20).
       01  WS-PARSED REDEFINES WS-RAW.
           05 WS-PART-A       PIC X(10).
           05 WS-PART-B       PIC 9(5) OCCURS 2 TIMES.
       01  WS-FLAG            PIC X VALUE 'N'.
           88 FLAG-OK         VALUE 'Y'.
       66  WS-ALIAS           RENAMES WS-PART-A.
       LOCAL-STORAGE SECTION.
       01  LS-TMP             PICTURE IS 9(4).
       LINKAGE SECTION.
       01  LK-PARM            PIC X(100).
       PROCEDURE DIVISION.
           GOBACK.
";
    let f = scan(src, "cbl");
    let items: Vec<(&str, &str, &str)> = f
        .defs
        .iter()
        .filter(|d| d.kind == "value")
        .map(|d| {
            (
                d.name.as_str(),
                d.signature.as_str(),
                d.owner.as_deref().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        items,
        [
            ("IN-REC", "01 IN-REC", "DATADEMO"),
            ("IN-KEY", "05 IN-KEY PIC X(10)", "DATADEMO"),
            ("WS-TOTAL", "77 WS-TOTAL PIC S9(7)V99", "DATADEMO"),
            ("WS-RAW", "01 WS-RAW PIC X(20)", "DATADEMO"),
            ("WS-PARSED", "01 WS-PARSED REDEFINES WS-RAW", "DATADEMO"),
            ("WS-PART-A", "05 WS-PART-A PIC X(10)", "DATADEMO"),
            ("WS-PART-B", "05 WS-PART-B PIC 9(5) OCCURS 2", "DATADEMO"),
            ("WS-FLAG", "01 WS-FLAG PIC X", "DATADEMO"),
            ("FLAG-OK", "88 FLAG-OK", "DATADEMO"),
            ("WS-ALIAS", "66 WS-ALIAS", "DATADEMO"),
            ("LS-TMP", "01 LS-TMP PIC 9(4)", "DATADEMO"),
            ("LK-PARM", "01 LK-PARM PIC X(100)", "DATADEMO"),
        ]
    );
    let redefs: Vec<(&str, i32)> = f
        .cobol_field_refs
        .iter()
        .filter(|r| r.kind == FieldRefKind::Redefines)
        .map(|r| (r.name.as_str(), r.range[0] + 1))
        .collect();
    assert_eq!(redefs, [("WS-RAW", 12)]);
}

#[test]
fn procedure_division_emits_read_and_write_edges() {
    let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. FLDUSAGE.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       01  WS-A               PIC 9(4).
       01  WS-B               PIC 9(4).
       01  WS-C               PIC 9(4).
       01  WS-D               PIC 9(4).
       01  WS-E               PIC 9(4).
       01  WS-IDX             PIC 9(2).
       01  WS-TBL.
           05 WS-CELL         PIC 9(4) OCCURS 10.
       01  WS-REC             PIC X(80).
       01  WS-FLAG            PIC X.
           88 FLAG-DONE       VALUE 'Y'.
       PROCEDURE DIVISION.
       MAIN-PARA.
           MOVE WS-A TO WS-B WS-C.
           COMPUTE WS-D ROUNDED = WS-A + WS-B * 2.
           ADD WS-A 10 TO WS-B.
           ADD WS-A TO WS-B GIVING WS-E.
           IF WS-A > 0 AND FLAG-DONE
               MOVE WS-CELL(WS-IDX) TO WS-C
           END-IF.
           READ IN-FILE INTO WS-REC.
           GOBACK.
";
    let f = scan(src, "cbl");
    let refs: Vec<(&str, FieldRefKind, i32)> = f
        .cobol_field_refs
        .iter()
        .map(|r| (r.name.as_str(), r.kind, r.range[0] + 1))
        .collect();
    assert_eq!(
        refs,
        [
            // MOVE WS-A TO WS-B WS-C
            ("WS-A", FieldRefKind::Read, 18),
            ("WS-B", FieldRefKind::Write, 18),
            ("WS-C", FieldRefKind::Write, 18),
            // COMPUTE WS-D ROUNDED = WS-A + WS-B * 2
            ("WS-D", FieldRefKind::Write, 19),
            ("WS-A", FieldRefKind::Read, 19),
            ("WS-B", FieldRefKind::Read, 19),
            // ADD WS-A 10 TO WS-B (without GIVING: WS-B read & written)
            ("WS-A", FieldRefKind::Read, 20),
            ("WS-B", FieldRefKind::Read, 20),
            ("WS-B", FieldRefKind::Write, 20),
            // ADD WS-A TO WS-B GIVING WS-E (with GIVING: WS-B read only, WS-E written)
            ("WS-A", FieldRefKind::Read, 21),
            ("WS-B", FieldRefKind::Read, 21),
            ("WS-E", FieldRefKind::Write, 21),
            // IF WS-A > 0 AND FLAG-DONE
            ("WS-A", FieldRefKind::Read, 22),
            ("FLAG-DONE", FieldRefKind::Read, 22),
            // MOVE WS-CELL(WS-IDX) TO WS-C
            ("WS-IDX", FieldRefKind::Read, 23),
            ("WS-CELL", FieldRefKind::Read, 23),
            ("WS-C", FieldRefKind::Write, 23),
            // READ IN-FILE INTO WS-REC
            ("WS-REC", FieldRefKind::Write, 25),
        ]
    );
}

#[test]
fn move_corresponding_expands_matching_child_fields() {
    let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. CORRDEMO.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       01  WS-IN-REC.
           05 CUST-ID         PIC 9(6).
           05 CUST-NAME       PIC X(20).
           05 IN-ONLY         PIC X(5).
       01  WS-OUT-REC.
           05 CUST-NAME       PIC X(20).
           05 OUT-ONLY        PIC X(5).
           05 CUST-ID         PIC 9(6).
       PROCEDURE DIVISION.
       MAIN-PARA.
           MOVE CORRESPONDING WS-IN-REC TO WS-OUT-REC.
           MOVE CORR WS-IN-REC TO WS-OUT-REC.
           GOBACK.
";
    let f = scan(src, "cbl");
    let refs: Vec<(&str, Option<&str>, FieldRefKind, i32)> = f
        .cobol_field_refs
        .iter()
        .map(|r| (r.name.as_str(), r.within.as_deref(), r.kind, r.range[0] + 1))
        .collect();
    assert_eq!(
        refs,
        [
            ("CUST-ID", Some("WS-IN-REC"), FieldRefKind::Read, 15),
            ("CUST-ID", Some("WS-OUT-REC"), FieldRefKind::Write, 15),
            ("CUST-NAME", Some("WS-IN-REC"), FieldRefKind::Read, 15),
            ("CUST-NAME", Some("WS-OUT-REC"), FieldRefKind::Write, 15),
            ("CUST-ID", Some("WS-IN-REC"), FieldRefKind::Read, 16),
            ("CUST-ID", Some("WS-OUT-REC"), FieldRefKind::Write, 16),
            ("CUST-NAME", Some("WS-IN-REC"), FieldRefKind::Read, 16),
            ("CUST-NAME", Some("WS-OUT-REC"), FieldRefKind::Write, 16),
        ]
    );
}

#[test]
fn regression_759_cobol_continuation_source_period_exec_and_data() {
    // 1. Fixed col-7 `-` continuation joins hyphenated COBOL word tokens.
    let cont_word = "\
000100 IDENTIFICATION DIVISION.
000200 PROGRAM-ID. CONTWORD.
000300 PROCEDURE DIVISION.
000400 MAIN-PARA.
000500     PERFORM LONG-PARAGRAPH-
000600-            NAME.
000700     GOBACK.*> inline comment right after period
000800 LONG-PARAGRAPH-NAME.
000900     EXIT.
";
    let f = scan(cont_word, "cbl");
    assert_eq!(names(&f), ["CONTWORD", "MAIN-PARA", "LONG-PARAGRAPH-NAME"]);
    assert_eq!(
        f.calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        ["LONG-PARAGRAPH-NAME"]
    );

    // 2. Fixed-col `000100 >>SOURCE FORMAT IS FREE`.
    let fixed_source_free = "\
000100 >>SOURCE FORMAT IS FREE
identification division.
program-id. srcfree.
procedure division.
main-para.
    perform helper.
    goback.*> trailing note
helper.
    exit.
";
    let f2 = scan(fixed_source_free, "cbl");
    assert_eq!(names(&f2), ["SRCFREE", "main-para", "helper"]);
    assert_eq!(
        f2.calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        ["helper"]
    );

    // 3. Small copybook with 2 non-fixed col-7 chars stays fixed-format.
    let small_cpy = concat!(
        "      * note 1\n",
        "      * note 2\n",
        "       01  WS-HDR.\n",
        "           05 WS-A PIC X.\n",
        "ABCDEFG\n",
        "HIJKLMN\n",
    );
    let f3 = scan(small_cpy, "cpb");
    assert!(
        f3.defs
            .iter()
            .any(|d| d.name == "WS-HDR" && d.kind == "value"),
        "expected WS-HDR data item in fixed-format .cpb copybook"
    );

    // 4. EXEC SQL INCLUDE LIB/MEM END-EXEC preserves `/`.
    let sql_inc = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. SQLINC.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
           EXEC SQL INCLUDE MYLIB/MYMEM END-EXEC.
       PROCEDURE DIVISION.
       MAIN-PARA.
           GOBACK.
";
    let f4 = scan(sql_inc, "cbl");
    assert_eq!(copy_names(&f4), ["MYLIB/MYMEM"]);

    // 5. Unclosed EXEC does not swallow the rest of the file.
    let unclosed_exec = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. UNCLOSED.
       PROCEDURE DIVISION.
       MAIN-PARA.
           EXEC CICS RETURN
           PERFORM AFTER-EXEC.
       AFTER-EXEC.
           GOBACK.
";
    let f5 = scan(unclosed_exec, "cbl");
    assert!(
        names(&f5).contains(&"AFTER-EXEC".to_string()),
        "unclosed EXEC must not swallow AFTER-EXEC"
    );

    // 6. Large EXEC CICS > 128 tokens still finds PROGRAM('TARGET').
    let mut big_exec = String::from(
        "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. BIGCICS.
       PROCEDURE DIVISION.
       MAIN-PARA.
           EXEC CICS LINK\n",
    );
    for i in 0..140 {
        big_exec.push_str(&format!("               COMMAREA(WS-F{i})\n"));
    }
    big_exec.push_str(concat!(
        "               PROGRAM('BIGTGT')\n",
        "           END-EXEC.\n",
        "           GOBACK.\n",
    ));
    let f6 = scan(&big_exec, "cbl");
    assert!(
        f6.calls
            .iter()
            .any(|c| c.qualifier == CICS_CALL && c.name == "BIGTGT"),
        "large EXEC CICS should extract PROGRAM('BIGTGT')"
    );

    // 7. Keyword-named data items before PIC are preserved.
    let kw_data = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. KWDATA.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       01  KEY     PIC X(4).
       01  INDEX   PIC 9(4).
       01  SIGN    PIC X.
       01  VALUE   PIC X(8).
       01  DISPLAY PIC X(2).
       PROCEDURE DIVISION.
       MAIN-PARA.
           GOBACK.
";
    let f7 = scan(kw_data, "cbl");
    let items: Vec<&str> = f7
        .defs
        .iter()
        .filter(|d| d.kind == "value")
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(items, ["KEY", "INDEX", "SIGN", "VALUE", "DISPLAY"]);

    // 8. ADD A TO B(IDX) without GIVING emits IDX Read once, B Read and Write once each.
    let add_sub = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. ADDSUB.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       01  WS-A   PIC 9(4).
       01  WS-IDX PIC 9(2).
       01  WS-TBL.
           05 WS-B PIC 9(4) OCCURS 5.
       PROCEDURE DIVISION.
       MAIN-PARA.
           ADD WS-A TO WS-B(WS-IDX).
           GOBACK.
";
    let f8 = scan(add_sub, "cbl");
    let refs: Vec<(&str, FieldRefKind)> = f8
        .cobol_field_refs
        .iter()
        .map(|r| (r.name.as_str(), r.kind))
        .collect();
    assert_eq!(
        refs,
        [
            ("WS-A", FieldRefKind::Read),
            ("WS-IDX", FieldRefKind::Read),
            ("WS-B", FieldRefKind::Read),
            ("WS-B", FieldRefKind::Write),
        ]
    );

    // 9. MOVE CORR preserves OF/IN qualifiers.
    let corr_qual = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. CORRQUAL.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       01  WS-IN.
           05 HDR.
              10 FLD PIC X(4).
       01  WS-OUT.
           05 HDR.
              10 FLD PIC X(4).
       PROCEDURE DIVISION.
       MAIN-PARA.
           MOVE CORR HDR OF WS-IN TO HDR OF WS-OUT.
           GOBACK.
";
    let f9 = scan(corr_qual, "cbl");
    assert!(
        f9.cobol_field_refs
            .iter()
            .any(|r| r.name == "FLD" && r.kind == FieldRefKind::Read),
        "MOVE CORR with OF qualifiers should expand FLD read"
    );
    assert!(
        f9.cobol_field_refs
            .iter()
            .any(|r| r.name == "FLD" && r.kind == FieldRefKind::Write),
        "MOVE CORR with OF qualifiers should expand FLD write"
    );

    // 10. Sequential programs without END PROGRAM do not nest.
    let seq_progs = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. FIRSTP.
       PROCEDURE DIVISION.
       P1.
           EXIT.
       IDENTIFICATION DIVISION.
       PROGRAM-ID. SECONDP.
       PROCEDURE DIVISION.
       P2.
           EXIT.
";
    let f10 = scan(seq_progs, "cbl");
    let first_p = f10.defs.iter().find(|d| d.name == "FIRSTP").unwrap();
    let second_p = f10.defs.iter().find(|d| d.name == "SECONDP").unwrap();
    assert!(
        first_p.span[2] < second_p.span[0],
        "FIRSTP span {:?} must end before SECONDP starts at {}",
        first_p.span,
        second_p.span[0]
    );
}

#[test]
fn regression_759_copy_missing_lib_fails_closed_and_transitive_target_field() {
    // COPY X OF MISSING_LIB must not fall back to another library's X.
    let defs = vec![
        {
            let mut d = Def::new(
                "CUSTREC".into(),
                "type",
                [0, 0, 0, 7],
                [0, 0, 5, 1000],
                format!("{COPYBOOK_SIG}CUSTREC"),
            );
            d.file = 1;
            d
        },
        {
            let mut d = Def::new(
                "CUST-ID".into(),
                "value",
                [0, 0, 0, 7],
                [0, 0, 0, 1000],
                "05 CUST-ID PIC 9(6)".into(),
            );
            d.file = 2;
            d.owner = Some(String::new());
            d
        },
        {
            let mut d = Def::new(
                "BASE".into(),
                "type",
                [0, 0, 0, 4],
                [0, 0, 5, 1000],
                format!("{COPYBOOK_SIG}BASE"),
            );
            d.file = 2;
            d
        },
        {
            let mut d = Def::new(
                "MID".into(),
                "type",
                [0, 0, 0, 3],
                [0, 0, 5, 1000],
                format!("{COPYBOOK_SIG}MID"),
            );
            d.file = 3;
            d
        },
    ];
    let mut copy_missing = Call::new("CUSTREC".into(), COPY.into(), [0, 0, 0, 7]);
    copy_missing.file = 0;
    copy_missing.within = vec!["MISSING_LIB".into()];

    let mut copy_mid = Call::new("MID".into(), COPY.into(), [0, 0, 0, 3]);
    copy_mid.file = 0;
    copy_mid.within = vec!["LIBA".into()];

    let mut copy_base = Call::new("BASE".into(), COPY.into(), [0, 0, 0, 4]);
    copy_base.file = 3;
    copy_base.within = vec!["LIBA".into()];

    let calls = vec![copy_missing, copy_mid, copy_base];
    let paths = [
        "app/MAIN.cbl",
        "app/OTHER_LIB/CUSTREC.cpy",
        "app/LIBA/BASE.cpy",
        "app/LIBA/MID.cpy",
    ];
    let ix = index(&defs, &calls, |_| true, |f| paths[f]);

    assert_eq!(target(&calls[0], &ix), None);

    let fref = FieldRef {
        name: "CUST-ID".into(),
        prog: "MAIN".into(),
        within: None,
        file: 0,
        range: [1, 0, 1, 7],
        kind: FieldRefKind::Read,
    };
    assert_eq!(target_field(&fref, &ix), Some(1));
}

#[test]
fn tokens_and_exec_blocks_matches_separate_calls_with_unicode_and_tabs() {
    let src = concat!(
        "       >>SOURCE FORMAT IS FREE\n",
        "       IDENTIFICATION DIVISION.\n",
        "       PROGRAM-ID.\tUNICODE-TEST.\n",
        "       *> café comment with unicode\n",
        "       EXEC SQL\n",
        "           SELECT 'éàü' FROM CUST\n",
        "       END-EXEC.\n",
        "       EXEC CICS READ DATASET('MYFILE') END-EXEC.\n",
        "       STOP RUN.\n",
    );
    let (toks_only, lines_only) = tokens(src);
    let blocks_only = exec_blocks(src);
    let (toks_both, lines_both, blocks_both) = tokens_and_exec_blocks(src);

    assert_eq!(lines_both, lines_only);
    assert_eq!(toks_both.len(), toks_only.len());
    for (a, b) in toks_both.iter().zip(toks_only.iter()) {
        assert!(a.kind == b.kind);
        assert_eq!((&a.raw, &a.up, a.row, a.col), (&b.raw, &b.up, b.row, b.col));
    }
    assert_eq!(blocks_both.len(), blocks_only.len());
    assert_eq!(blocks_both.len(), 2);
    assert_eq!(blocks_both[0].start_line, 5);
    assert_eq!(blocks_both[1].start_line, 8);
    for (a, b) in blocks_both.iter().zip(blocks_only.iter()) {
        assert!(a.kind == b.kind);
        assert_eq!(a.start_line, b.start_line);
        assert_eq!(a.end_line, b.end_line);
        assert_eq!(a.toks.len(), b.toks.len());
    }
}
