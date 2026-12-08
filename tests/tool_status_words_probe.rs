//! A tool status has two spellings, and they stay two.
//!
//! The transcript used to print [`ToolStatus::as_wire`] straight into a tool row,
//! so a person read the English machine word "completed" beside a badge. The row
//! is prose and gets its own word; the wire keeps the contract word.
//!
//! [`ToolStatus::as_word`]: warp_agent::harness::ToolStatus::as_word
//! [`ToolStatus::as_wire`]: warp_agent::harness::ToolStatus::as_wire

use warp_agent::harness::ToolStatus;

/// Every variant, so a new one cannot arrive without a word and a wire spelling.
const ALL: [ToolStatus; 4] = [
    ToolStatus::Pending,
    ToolStatus::Running,
    ToolStatus::Completed,
    ToolStatus::Failed,
];

#[test]
fn a_person_reads_the_transcript_word() {
    let words: Vec<&str> = ALL.iter().map(|s| s.as_word()).collect();
    assert_eq!(words, ["waiting", "running", "done", "failed"]);
}

#[test]
fn the_wire_keeps_its_own_spelling() {
    let words: Vec<&str> = ALL.iter().map(|s| s.as_wire()).collect();
    assert_eq!(words, ["pending", "running", "completed", "error"]);
}

#[test]
fn the_two_vocabularies_cannot_be_collapsed() {
    // `Running` is the same word on both sides; every other variant must differ,
    // or a later edit could fold `as_word` back onto `as_wire` unnoticed.
    for status in ALL {
        let (word, wire) = (status.as_word(), status.as_wire());
        if status == ToolStatus::Running {
            assert_eq!(word, wire);
        } else {
            assert_ne!(
                word, wire,
                "{status:?} reads the wire word in the transcript again"
            );
        }
    }

    assert_eq!(ToolStatus::Completed.as_word(), "done");
    assert_eq!(ToolStatus::Completed.as_wire(), "completed");
    assert_eq!(ToolStatus::Failed.as_word(), "failed");
    assert_eq!(ToolStatus::Failed.as_wire(), "error");
}
