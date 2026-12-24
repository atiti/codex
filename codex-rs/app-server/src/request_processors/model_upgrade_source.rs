use std::io;
use std::io::Cursor;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;

use codex_protocol::protocol::EventMsg;
use codex_rollout::ReverseJsonlScanner;
use codex_rollout::ScanOutcome;

/// Check a bounded suffix of the flushed rollout before admitting an upgrade.
pub(super) fn model_upgrade_source_is_current(path: &Path, expected: &str) -> io::Result<bool> {
    const MAX_TAIL_BYTES: u64 = 4 * 1024 * 1024;
    let mut source = codex_rollout::open_rollout_seekable_reader(path, || false)?;
    let end = source.seek(SeekFrom::End(0))?;
    let offset = end.saturating_sub(MAX_TAIL_BYTES);
    let start = offset.saturating_sub(1);
    source.seek(SeekFrom::Start(start))?;
    let mut tail = vec![0; usize::try_from(end - start).map_err(std::io::Error::other)?];
    source.read_exact(&mut tail)?;
    let complete = if offset == 0 {
        &tail[..]
    } else if let Some(newline) = tail.iter().position(|byte| *byte == b'\n') {
        &tail[newline + 1..]
    } else {
        return Ok(false);
    };
    let mut scanner = ReverseJsonlScanner::new(Cursor::new(complete))?;
    while let Some(record) = scanner.scan_next_rollout_line()? {
        let ScanOutcome::Parsed(line) = record else {
            return Ok(false);
        };
        match line.item.event_msg() {
            Some(EventMsg::TurnComplete(turn)) => {
                return Ok(turn.turn_id == expected && turn.error.is_none());
            }
            Some(EventMsg::ThreadRolledBack(event)) if event.num_turns > 0 => return Ok(false),
            _ => {}
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const COMPLETE: &[u8] = b"{\"timestamp\":\"2026-12-15T12:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"source\",\"last_agent_message\":null}}\n";
    const ROLLBACK: &[u8] = b"{\"timestamp\":\"2026-12-15T12:00:01Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"thread_rolled_back\",\"num_turns\":1}}\n";

    #[test]
    fn rejects_removed_or_unverifiable_source() -> io::Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(COMPLETE)?;
        assert!(model_upgrade_source_is_current(file.path(), "source")?);

        file.write_all(ROLLBACK)?;
        assert!(!model_upgrade_source_is_current(file.path(), "source")?);

        file.write_all(COMPLETE)?;
        assert!(model_upgrade_source_is_current(file.path(), "source")?);

        file.write_all(b"{\"type\":")?;
        assert!(!model_upgrade_source_is_current(file.path(), "source")?);
        Ok(())
    }
}
