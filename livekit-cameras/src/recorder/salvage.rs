use super::RecorderError;
use std::{fs::OpenOptions, io::BufWriter, path::Path};

/// What [`salvage_mcap`] kept from an interrupted recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Salvage {
    /// Messages copied into the new file, in file order.
    pub messages: u64,
    /// Input bytes after the last whole record, which the messages cannot be read from. Zero for a
    /// finished recording.
    pub bytes_dropped: u64,
    /// Whether the input was a finished recording, with its summary. `false` means the messages
    /// may stop before the recording did.
    pub complete: bool,
}

/// An MCAP file starts with this many magic bytes, then a sequence of records.
const MAGIC_LEN: usize = 8;
/// Each record is an opcode byte and a little-endian `u64` body length, then the body.
const RECORD_HEADER_LEN: usize = 9;

/// The offset just past the record that starts at `start`, if that record is whole in `data`.
fn record_end(data: &[u8], start: usize) -> Option<usize> {
    let length = data.get(start + 1..start + RECORD_HEADER_LEN)?;
    let length = usize::try_from(u64::from_le_bytes(<[u8; 8]>::try_from(length).ok()?)).ok()?;
    let next = start.checked_add(RECORD_HEADER_LEN)?.checked_add(length)?;
    (next <= data.len()).then_some(next)
}

/// The offset just past the last record that is whole in `data`.
fn whole_records_end(data: &[u8]) -> usize {
    let mut end = MAGIC_LEN;
    while let Some(next) = record_end(data, end) {
        end = next;
    }
    end
}

/// Copy every complete message from an unfinished MCAP into a new, indexed MCAP at `output`.
///
/// A recorder that stops before it finishes leaves its file without the summary and footer, and
/// its last chunk may be cut short. This reads the messages that are complete and writes them with
/// a fresh summary. The input is only read, and `output` must not exist yet.
///
/// # Errors
/// Returns an error when the input cannot be read, when `output` already exists, or when the input
/// has no readable MCAP header.
pub fn salvage_mcap(input: &Path, output: &Path) -> Result<Salvage, RecorderError> {
    let data = std::fs::read(input)?;
    let stream = mcap::read::MessageStream::new_with_options(
        &data,
        mcap::read::Options::IgnoreEndMagic.into(),
    )?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    let mut writer = mcap::Writer::new(BufWriter::new(file))?;
    let mut messages = 0;
    for message in stream {
        let Ok(message) = message else { break };
        writer.write(&message)?;
        messages += 1;
    }
    writer.finish()?;
    let complete = matches!(mcap::Summary::read(&data), Ok(Some(_)));
    let bytes_dropped = if complete {
        0
    } else {
        (data.len() - whole_records_end(&data)) as u64
    };
    Ok(Salvage {
        messages,
        bytes_dropped,
        complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn recording(messages: u32) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut buffer = std::io::Cursor::new(Vec::new());
        {
            let mut writer = mcap::WriteOptions::new()
                .chunk_size(Some(256))
                .create(&mut buffer)?;
            let schema = writer.add_schema("synthetic", "json", b"{}")?;
            let channel = writer.add_channel(schema, "/synthetic", "json", &BTreeMap::new())?;
            for sequence in 0..messages {
                writer.write_to_known_channel(
                    &mcap::records::MessageHeader {
                        channel_id: channel,
                        sequence,
                        log_time: u64::from(sequence),
                        publish_time: u64::from(sequence),
                    },
                    &u64::from(sequence).to_le_bytes(),
                )?;
            }
            writer.finish()?;
        }
        Ok(buffer.into_inner())
    }

    fn payloads(data: &[u8]) -> Result<Vec<Vec<u8>>, Box<dyn std::error::Error>> {
        Ok(mcap::MessageStream::new(data)?
            .map(|message| message.map(|message| message.data.into_owned()))
            .collect::<Result<_, _>>()?)
    }

    #[test]
    fn a_cut_recording_keeps_its_complete_messages_and_gets_a_summary()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let whole = recording(40)?;
        let expected = payloads(&whole)?;
        // Cut in the middle of the data section, leaving the summary and footer out.
        let cut = &whole[..whole.len() / 2];
        let input = directory.path().join("recording.mcap");
        std::fs::write(&input, cut)?;
        let output = directory.path().join("salvaged.mcap");

        let salvage = salvage_mcap(&input, &output)?;

        assert!(!salvage.complete);
        assert!(salvage.bytes_dropped > 0);
        assert!(salvage.bytes_dropped < cut.len() as u64);
        let salvaged = std::fs::read(&output)?;
        assert!(mcap::Summary::read(&salvaged)?.is_some());
        let kept = payloads(&salvaged)?;
        assert_eq!(kept.len() as u64, salvage.messages);
        assert_ne!(kept.len(), 0);
        assert!(kept.len() < expected.len());
        assert_eq!(kept, expected[..kept.len()]);
        Ok(())
    }

    #[test]
    fn a_complete_recording_is_copied_whole() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let whole = recording(12)?;
        let input = directory.path().join("recording.mcap");
        std::fs::write(&input, &whole)?;
        let output = directory.path().join("salvaged.mcap");

        let salvage = salvage_mcap(&input, &output)?;

        assert_eq!(salvage.messages, 12);
        assert_eq!(salvage.bytes_dropped, 0);
        assert!(salvage.complete);
        assert_eq!(payloads(&std::fs::read(&output)?)?, payloads(&whole)?);
        Ok(())
    }

    #[test]
    fn an_existing_output_is_not_overwritten() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let input = directory.path().join("recording.mcap");
        std::fs::write(&input, recording(3)?)?;
        let output = directory.path().join("salvaged.mcap");
        std::fs::write(&output, b"keep")?;

        assert!(salvage_mcap(&input, &output).is_err());
        assert_eq!(std::fs::read(&output)?, b"keep");
        Ok(())
    }
}
