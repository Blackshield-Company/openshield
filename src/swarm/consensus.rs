#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Status of a consensus entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum EntryStatus {
    Pending,
    Approved,
    Rejected,
}

/// A single entry in the consensus memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsensusEntry {
    pub id: String,
    pub author: String,
    pub task: String,
    pub content: String,
    pub approvals: Vec<String>,
    pub rejections: Vec<String>,
    pub status: EntryStatus,
    pub timestamp: u64,
    /// The agents asked to review this entry. Only their votes count.
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// What the reviewers who rejected it said.
    #[serde(default)]
    pub feedback: Vec<String>,
}

/// Shared consensus memory that all agents read and write to.
pub struct ConsensusMemory {
    mode: String,
    entries: HashMap<String, ConsensusEntry>,
}

/// Where an entry stands with these votes from `reviewers` reviewers.
///
/// - `unanimous`: every reviewer approved; one rejection rejects.
/// - `leader_decides`: the first vote decides.
/// - `majority` (and any other value): more than half approved; rejected
///   once a majority can no longer be reached.
///
/// With no reviewer nothing is decided: the author's own opinion of the
/// work is not a vote.
fn decide(mode: &str, reviewers: usize, approvals: usize, rejections: usize) -> EntryStatus {
    if reviewers == 0 {
        return EntryStatus::Pending;
    }
    match mode {
        "unanimous" => {
            if rejections > 0 {
                EntryStatus::Rejected
            } else if approvals >= reviewers {
                EntryStatus::Approved
            } else {
                EntryStatus::Pending
            }
        }
        "leader_decides" => {
            if approvals > 0 {
                EntryStatus::Approved
            } else if rejections > 0 {
                EntryStatus::Rejected
            } else {
                EntryStatus::Pending
            }
        }
        _ => {
            if approvals * 2 > reviewers {
                EntryStatus::Approved
            } else if rejections * 2 >= reviewers {
                EntryStatus::Rejected
            } else {
                EntryStatus::Pending
            }
        }
    }
}

impl ConsensusMemory {
    /// Create a new consensus memory with the given mode.
    pub fn new(mode: &str) -> Self {
        Self {
            mode: mode.to_string(),
            entries: HashMap::new(),
        }
    }

    /// Add a new entry to the consensus memory.
    pub fn add_entry(&mut self, entry: ConsensusEntry) {
        self.entries.insert(entry.id.clone(), entry);
    }

    /// Forget everything.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// One entry.
    pub fn entry(&self, entry_id: &str) -> Option<&ConsensusEntry> {
        self.entries.get(entry_id)
    }

    /// Record a reviewer's vote. Returns the entry's new status when this
    /// vote decided it, `None` when it is still open or the vote does not
    /// count: the entry is unknown or already decided, or the voter wrote
    /// the entry or was not asked to review it.
    pub fn vote(
        &mut self,
        entry_id: &str,
        reviewer: &str,
        approve: bool,
        feedback: &str,
    ) -> Option<EntryStatus> {
        let entry = self.entries.get_mut(entry_id)?;
        if entry.status != EntryStatus::Pending
            || entry.author == reviewer
            || !entry.reviewers.iter().any(|r| r == reviewer)
        {
            return None;
        }
        // One vote each; the last one stands.
        entry.approvals.retain(|r| r != reviewer);
        entry.rejections.retain(|r| r != reviewer);
        if approve {
            entry.approvals.push(reviewer.to_string());
        } else {
            entry.rejections.push(reviewer.to_string());
            if !feedback.trim().is_empty() {
                entry.feedback.push(feedback.trim().to_string());
            }
        }
        Self::settle(&self.mode, entry)
    }

    /// A reviewer could not review (its model call failed): the entry is
    /// decided by the others. Returns the new status when that settles it.
    pub fn withdraw(&mut self, entry_id: &str, reviewer: &str) -> Option<EntryStatus> {
        let entry = self.entries.get_mut(entry_id)?;
        if entry.status != EntryStatus::Pending {
            return None;
        }
        entry.reviewers.retain(|r| r != reviewer);
        entry.approvals.retain(|r| r != reviewer);
        entry.rejections.retain(|r| r != reviewer);
        Self::settle(&self.mode, entry)
    }

    fn settle(mode: &str, entry: &mut ConsensusEntry) -> Option<EntryStatus> {
        let status = decide(
            mode,
            entry.reviewers.len(),
            entry.approvals.len(),
            entry.rejections.len(),
        );
        if status == EntryStatus::Pending {
            return None;
        }
        entry.status = status.clone();
        Some(status)
    }

    /// Approve an entry by a reviewer.
    pub fn approve_entry(&mut self, entry_id: &str, reviewer: &str) {
        self.vote(entry_id, reviewer, true, "");
    }

    /// Reject an entry by a reviewer with feedback.
    pub fn reject_entry(&mut self, entry_id: &str, reviewer: &str, feedback: &str) {
        self.vote(entry_id, reviewer, false, feedback);
    }

    /// Get all entries.
    pub fn entries(&self) -> Vec<ConsensusEntry> {
        self.entries.values().cloned().collect()
    }

    /// Get the number of entries.
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Get entries by status.
    pub fn entries_by_status(&self, status: EntryStatus) -> Vec<&ConsensusEntry> {
        self.entries
            .values()
            .filter(|e| e.status == status)
            .collect()
    }

    /// Get the consensus document as a formatted string.
    pub fn to_document(&self) -> String {
        let mut doc = String::from("# Consensus Memory\n\n");

        for entry in self.entries.values() {
            let status_icon = match entry.status {
                EntryStatus::Pending => "⏳",
                EntryStatus::Approved => "✅",
                EntryStatus::Rejected => "❌",
            };

            doc.push_str(&format!(
                "## {} {}\n\n**Author:** {}\n**Task:** {}\n**Status:** {}\n**Approvals:** {}\n**Rejections:** {}\n\n{}
\n---\n\n",
                status_icon,
                entry.id,
                entry.author,
                entry.task,
                match entry.status {
                    EntryStatus::Pending => "Pending",
                    EntryStatus::Approved => "Approved",
                    EntryStatus::Rejected => "Rejected",
                },
                entry.approvals.join(", "),
                entry.rejections.join(", "),
                entry.content
            ));
        }

        doc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, reviewers: &[&str]) -> ConsensusEntry {
        ConsensusEntry {
            id: id.to_string(),
            author: "author".to_string(),
            task: "Design API".to_string(),
            content: "API spec".to_string(),
            approvals: vec![],
            rejections: vec![],
            status: EntryStatus::Pending,
            timestamp: 0,
            reviewers: reviewers.iter().map(|r| r.to_string()).collect(),
            feedback: vec![],
        }
    }

    fn status(mem: &ConsensusMemory, id: &str) -> EntryStatus {
        mem.entry(id).unwrap().status.clone()
    }

    #[test]
    fn test_consensus_add_entry() {
        let mut mem = ConsensusMemory::new("majority");
        mem.add_entry(entry("test-1", &[]));
        assert_eq!(mem.entry_count(), 1);
        mem.clear();
        assert_eq!(mem.entry_count(), 0);
    }

    #[test]
    fn majority_needs_more_than_half_of_the_reviewers() {
        let mut mem = ConsensusMemory::new("majority");
        mem.add_entry(entry("e", &["r1", "r2", "r3"]));
        assert_eq!(mem.vote("e", "r1", true, ""), None);
        assert_eq!(status(&mem, "e"), EntryStatus::Pending);
        assert_eq!(mem.vote("e", "r2", true, ""), Some(EntryStatus::Approved));
        // Decided: later votes change nothing.
        assert_eq!(mem.vote("e", "r3", false, "no"), None);
        assert_eq!(status(&mem, "e"), EntryStatus::Approved);

        mem.add_entry(entry("f", &["r1", "r2", "r3"]));
        assert_eq!(mem.vote("f", "r1", false, "too vague"), None);
        assert_eq!(mem.vote("f", "r2", false, " "), Some(EntryStatus::Rejected));
        assert_eq!(mem.entry("f").unwrap().feedback, vec!["too vague"]);

        // One reviewer: its vote is the majority, either way.
        mem.add_entry(entry("g", &["r1"]));
        assert_eq!(mem.vote("g", "r1", false, "x"), Some(EntryStatus::Rejected));
        // Two reviewers who disagree: no majority for it.
        mem.add_entry(entry("h", &["r1", "r2"]));
        assert_eq!(mem.vote("h", "r1", true, ""), None);
        assert_eq!(mem.vote("h", "r2", false, "x"), Some(EntryStatus::Rejected));
    }

    #[test]
    fn only_the_reviewers_asked_have_a_vote() {
        for mode in ["majority", "unanimous", "leader_decides", "something-else"] {
            let mut mem = ConsensusMemory::new(mode);
            mem.add_entry(entry("e", &["r1"]));
            // The author approving its own work decides nothing.
            assert_eq!(mem.vote("e", "author", true, ""), None, "{mode}");
            assert_eq!(mem.vote("e", "passer-by", true, ""), None, "{mode}");
            assert_eq!(mem.vote("missing", "r1", true, ""), None, "{mode}");
            assert_eq!(status(&mem, "e"), EntryStatus::Pending, "{mode}");
            assert!(mem.entry("e").unwrap().approvals.is_empty());

            // An entry nobody was asked to review stays open.
            mem.add_entry(entry("alone", &[]));
            mem.approve_entry("alone", "author");
            assert_eq!(status(&mem, "alone"), EntryStatus::Pending, "{mode}");
        }
    }

    #[test]
    fn unanimous_takes_everyone_and_one_rejection_ends_it() {
        let mut mem = ConsensusMemory::new("unanimous");
        mem.add_entry(entry("e", &["r1", "r2"]));
        assert_eq!(mem.vote("e", "r1", true, ""), None);
        assert_eq!(mem.vote("e", "r2", true, ""), Some(EntryStatus::Approved));

        mem.add_entry(entry("f", &["r1", "r2"]));
        assert_eq!(mem.vote("f", "r1", true, ""), None);
        assert_eq!(
            mem.vote("f", "r2", false, "no"),
            Some(EntryStatus::Rejected)
        );
    }

    #[test]
    fn leader_decides_on_the_first_vote() {
        let mut mem = ConsensusMemory::new("leader_decides");
        mem.add_entry(entry("e", &["lead"]));
        mem.reject_entry("e", "lead", "redo it");
        assert_eq!(status(&mem, "e"), EntryStatus::Rejected);
    }

    #[test]
    fn a_vote_can_change_and_a_reviewer_can_drop_out() {
        let mut mem = ConsensusMemory::new("unanimous");
        mem.add_entry(entry("e", &["r1", "r2", "r3"]));
        mem.vote("e", "r1", true, "");
        mem.vote("e", "r1", true, "");
        assert_eq!(mem.entry("e").unwrap().approvals.len(), 1);
        mem.vote("e", "r2", true, "");
        // The third never answers: the two who did decide.
        assert_eq!(mem.withdraw("e", "r3"), Some(EntryStatus::Approved));

        // With every reviewer gone nothing is decided.
        mem.add_entry(entry("f", &["r1"]));
        assert_eq!(mem.withdraw("f", "r1"), None);
        assert_eq!(status(&mem, "f"), EntryStatus::Pending);
    }

    #[test]
    fn test_consensus_document() {
        let mut mem = ConsensusMemory::new("majority");
        mem.add_entry(entry("test-1", &["agent-2"]));
        let doc = mem.to_document();
        assert!(doc.contains("Consensus Memory"));
        assert!(doc.contains("author"));
    }
}
