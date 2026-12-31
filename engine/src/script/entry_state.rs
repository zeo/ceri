// what a tab keeps for a page when another process shows the next one, written so that only
// the processes of the page's own site ever read it again

use super::*;

const MAX_STATE_BYTES: usize = 32 * 1024 * 1024;

impl HistoryState {
    // state that cannot be written, as one with a canvas in it, is left out
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut writer = StorageWriter::new();
        for text in [&self.key, &self.id, &self.referrer] {
            if writer
                .write_string(text, MAX_STORAGE_TEXT_BYTES, "history entry")
                .is_err()
            {
                writer.write_u32(0);
            }
        }
        for (value, instead) in [
            (&self.classic, CloneValue::Null),
            (&self.navigation, CloneValue::Undefined),
        ] {
            let start = writer.bytes.len();
            if write_clone_value(&mut writer, value, 0).is_err()
                || writer.bytes.len() > MAX_STATE_BYTES
            {
                writer.bytes.truncate(start);
                let _ = write_clone_value(&mut writer, &instead, 0);
            }
        }
        writer.bytes
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let mut reader = StorageReader::new(bytes);
        let mut text = || reader.read_string(MAX_STORAGE_TEXT_BYTES, "history entry");
        let (key, id, referrer) = (text()?, text()?, text()?);
        let mut context = CloneReadContext::new(MAX_STATE_BYTES);
        Ok(Self {
            key,
            id,
            referrer,
            classic: read_clone_value(&mut reader, &mut context, 0)?,
            navigation: read_clone_value(&mut reader, &mut context, 0)?,
        })
    }
}

impl StorageData {
    // the keys and values alone, which is all that sessionStorage has
    pub(crate) fn values_to_bytes(&self) -> Option<Vec<u8>> {
        if self.values.is_empty() {
            return None;
        }
        let mut writer = StorageWriter::new();
        writer
            .write_count(self.values.len(), MAX_STORAGE_VALUES, "storage values")
            .ok()?;
        for (key, value) in &self.values {
            writer
                .write_string(key, MAX_STORAGE_TEXT_BYTES, "storage key")
                .ok()?;
            writer
                .write_string(value, MAX_STORAGE_VALUE_BYTES, "storage value")
                .ok()?;
        }
        Some(writer.bytes)
    }

    pub(crate) fn with_values(bytes: &[u8]) -> io::Result<Self> {
        let mut reader = StorageReader::new(bytes);
        let mut storage = Self::new();
        for _ in 0..reader.read_count(MAX_STORAGE_VALUES, "storage values")? {
            let key = reader.read_string(MAX_STORAGE_TEXT_BYTES, "storage key")?;
            let value = reader.read_string(MAX_STORAGE_VALUE_BYTES, "storage value")?;
            storage.values.insert(key, value);
        }
        Ok(storage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_state_outlives_its_process_and_drops_what_cannot() {
        let mut state = HistoryState {
            classic: CloneValue::Array(vec![CloneValue::Number(4.0)]),
            navigation: CloneValue::String("open".into()),
            ..HistoryState::default()
        };
        state.set_referrer("https://a.test/".into());
        assert_eq!(HistoryState::from_bytes(&state.to_bytes()).unwrap(), state);
        assert!(HistoryState::from_bytes(&state.to_bytes()[..20]).is_err());

        state.referrer = "x".repeat(MAX_STORAGE_TEXT_BYTES + 1);
        state.classic = CloneValue::String("y".repeat(MAX_CLONE_STRING_BYTES + 1));
        let read = HistoryState::from_bytes(&state.to_bytes()).unwrap();
        assert_eq!(
            (read.referrer.as_str(), read.classic),
            ("", CloneValue::Null)
        );
        assert_eq!((read.key, read.navigation), (state.key, state.navigation));
    }

    #[test]
    fn session_storage_crosses_as_its_keys_and_values() {
        let mut storage = StorageData::new();
        assert_eq!(storage.values_to_bytes(), None);
        storage.values.insert("a".into(), "1".into());
        let read = StorageData::with_values(&storage.values_to_bytes().unwrap()).unwrap();
        assert_eq!(read.values, storage.values);
        assert!(StorageData::with_values(&[9, 0, 0, 0]).is_err());
    }
}
