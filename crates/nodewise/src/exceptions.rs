//! Exceptions: `exception <check>: <reason> fingerprint <hex> [needed <expr>]` on a node excuses
//! one of its checks (`slow`, or a check's name: `size`, `ui 12`, `layout`, `rebuild`). It holds
//! while the node is unchanged: a change of the node reopens the question once (the fingerprint no
//! longer matches). And it must still be needed: an exception that excuses nothing fails.

use nodewise_contract::parse_contract;

use crate::check::{CheckResult, Status};
use nodewise_core::db::Db;

/// Whether an exception's check names this result.
fn names(check: &str, r: &CheckResult) -> bool {
    if check == "slow" {
        return r.status == Status::Slow;
    }
    r.check == check
        || r.check.starts_with(&format!("{check} "))
        || (check == "layout" && r.message.as_deref().is_some_and(|m| m.contains("layout:")))
}

/// Applies the exceptions of the checked nodes to their results.
pub fn apply(db: &Db, nodes: &[String], results: &mut Vec<CheckResult>) {
    for id in nodes {
        let Some(n) = db.node(id) else { continue };
        let Some(c) = n.contract.as_ref().and_then(|c| parse_contract(&c.text).ok()) else { continue };
        for e in &c.exceptions {
            let label = format!("exception {}", e.check);
            let fp_ok =
                e.fingerprint.as_deref().is_some_and(|f| f.len() >= 4 && n.fingerprint.starts_with(f));
            let mut used = false;
            for r in results
                .iter_mut()
                .filter(|r| &r.node == id && r.status != Status::Passed && names(&e.check, r))
            {
                used = true;
                if fp_ok {
                    r.message =
                        Some(format!("{} — excused: {}", r.message.clone().unwrap_or_default(), e.reason));
                    r.status = Status::Passed;
                } else {
                    let why = match &e.fingerprint {
                        None => format!(
                            "its exception has no fingerprint: add `fingerprint {}` once you have checked it holds",
                            &n.fingerprint[..8]
                        ),
                        Some(f) => format!(
                            "the node changed since its exception was written (fingerprint {f}, now {}): check it still holds, then update the fingerprint",
                            &n.fingerprint[..8]
                        ),
                    };
                    r.message = Some(format!("{} — {why}", r.message.clone().unwrap_or_default()));
                }
            }
            if !used {
                let needed =
                    e.needed.as_deref().map(|x| format!(" (it was needed while {x})")).unwrap_or_default();
                results.push(CheckResult {
                    node: id.clone(),
                    check: label,
                    text: format!("exception {}: {}", e.check, e.reason),
                    status: Status::Failed,
                    ms: 0.0,
                    message: Some(format!(
                        "no longer needed: nothing it excuses fails now{needed}; remove it"
                    )),
                });
            }
        }
    }
}
