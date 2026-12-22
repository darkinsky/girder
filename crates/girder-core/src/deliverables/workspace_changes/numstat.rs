//! Parsing of `git diff-tree --numstat -z` output.
//!
//! Upstream `packages/deliverables/workspace-changes/src/numstat.ts`.

/// One `--numstat` record; paths are slash-separated and relative to the repository root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumstatEntry {
    /// Path after the change.
    pub path: String,
    /// Path before a detected rename.
    pub old_path: Option<String>,
    /// Lines added.
    pub added: u64,
    /// Lines deleted.
    pub deleted: u64,
    /// Git reported the file as binary.
    pub binary: bool,
}

/// Parse NUL-terminated numstat records.
pub fn parse_numstat(output: &str) -> Result<Vec<NumstatEntry>, String> {
    if output.is_empty() {
        return Ok(Vec::new());
    }
    if !output.ends_with('\0') {
        return Err("numstat output is not NUL-terminated".to_owned());
    }
    let mut queue: Vec<&str> = output.split('\0').collect();
    queue.pop();
    let mut entries = Vec::new();
    while !queue.is_empty() {
        let record = queue.remove(0);
        let first = record
            .find('\t')
            .ok_or_else(|| format!("malformed numstat record: {record}"))?;
        let second = record[first + 1..]
            .find('\t')
            .map(|offset| first + 1 + offset)
            .ok_or_else(|| format!("malformed numstat record: {record}"))?;
        let added = &record[..first];
        let deleted = &record[first + 1..second];
        let mut path = record[second + 1..].to_owned();
        let mut old_path = None;
        if path.is_empty() {
            let renamed_from = queue
                .first()
                .copied()
                .ok_or_else(|| "malformed numstat rename record".to_owned())?;
            queue.remove(0);
            let renamed_to = queue
                .first()
                .copied()
                .ok_or_else(|| "malformed numstat rename record".to_owned())?;
            queue.remove(0);
            old_path = Some(renamed_from.to_owned());
            path = renamed_to.to_owned();
        }
        let binary = added == "-";
        entries.push(NumstatEntry {
            path,
            old_path,
            added: if binary {
                0
            } else {
                added.parse().unwrap_or(0)
            },
            deleted: if binary {
                0
            } else {
                deleted.parse().unwrap_or(0)
            },
            binary,
        });
    }
    Ok(entries)
}
