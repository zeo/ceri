use super::operations::is_primitive;
use super::*;

// the members read from an audio or a video configuration, in order, with what they have to be
const AUDIO: &[(&str, Member)] = &[("contentType", Member::Text)];
const VIDEO: &[(&str, Member)] = &[
    ("bitrate", Member::Number),
    (
        "colorGamut",
        Member::Choice("ColorGamut", &["srgb", "p3", "rec2020"]),
    ),
    ("contentType", Member::Text),
    ("framerate", Member::Finite),
    (
        "hdrMetadataType",
        Member::Choice(
            "HdrMetadataType",
            &["smpteSt2086", "smpteSt2094-10", "smpteSt2094-40"],
        ),
    ),
    ("height", Member::Number),
    (
        "transferFunction",
        Member::Choice("TransferFunction", &["srgb", "pq", "hlg"]),
    ),
    ("width", Member::Number),
];

#[derive(Clone, Copy)]
enum Member {
    Text,
    Number,
    Finite,
    // the only kind that may be left out
    Choice(&'static str, &'static [&'static str]),
}

struct Track {
    mime: String,
    valid: bool,
    // hdr metadata would be ignored
    hdr: bool,
}

// a type of its own kind with at most a codecs parameter
fn valid_content_type(kind: &str, mime: &str) -> bool {
    let mut parts = mime.split(';').map(str::trim);
    let essence = parts.next().and_then(|essence| essence.split_once('/'));
    let named = essence.is_some_and(|(group, subtype)| {
        !subtype.is_empty()
            && (group.eq_ignore_ascii_case(kind) || group.eq_ignore_ascii_case("application"))
    });
    let codecs = |parameter: &str| {
        parameter.split_once('=').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("codecs") && value.matches('"').count() % 2 == 0
        })
    };
    named && parts.next().is_none_or(codecs) && parts.next().is_none()
}

// whether the type leaves no doubt about what has to be decoded
fn names_one_codec(mime: &str) -> bool {
    let mut parts = mime.split(';').map(str::trim);
    let essence = parts.next().unwrap_or_default();
    match parts.next() {
        Some(codecs) => !codecs.contains(','),
        None => ["audio/mpeg", "audio/flac", "audio/aac"]
            .iter()
            .any(|known| known.eq_ignore_ascii_case(essence)),
    }
}

impl ScriptRuntime {
    pub(super) fn media_capabilities_info(
        &mut self,
        encoding: bool,
        this: &Value,
        configuration: &Value,
    ) -> Value {
        match self.try_media_capabilities_info(encoding, this, configuration) {
            Ok(info) => Value::Promise(self.fulfilled_promise(info)),
            Err(error) => {
                let reason = self.take_thrown(error);
                Value::Promise(self.rejected_promise_value(reason))
            }
        }
    }

    fn try_media_capabilities_info(
        &mut self,
        encoding: bool,
        this: &Value,
        configuration: &Value,
    ) -> Result<Value, ScriptError> {
        let (method, dictionary, kinds, types): (_, _, _, &[&str]) = if encoding {
            (
                "encodingInfo",
                "MediaEncodingConfiguration",
                "MediaEncodingType",
                &["webrtc"],
            )
        } else {
            (
                "decodingInfo",
                "MediaDecodingConfiguration",
                "MediaDecodingType",
                &["file", "media-source", "webrtc"],
            )
        };
        let failed = format!("Failed to execute '{method}' on 'MediaCapabilities': ");
        let genuine = matches!(this.resolve(), Value::Object(object)
            if self.is_any_realms(&object, |realm| Some(&realm.navigator_apis.media_capabilities)));
        if !genuine {
            return Err(self.type_error(format!("{failed}Illegal invocation")));
        }
        let configuration = configuration.resolve();
        if is_primitive(&configuration) {
            return Err(self.type_error(format!(
                "{failed}The provided value is not of type '{dictionary}'."
            )));
        }
        let audio = self.media_track(&configuration, "audio", "AudioConfiguration", &failed)?;
        let video = self.media_track(&configuration, "video", "VideoConfiguration", &failed)?;
        // there is no key system to decrypt with
        let encrypted = !encoding
            && !matches!(
                self.get_property(&configuration, "keySystemConfiguration")?,
                Value::Undefined
            );
        let prefix = format!("{failed}Failed to read the 'type' property from '{dictionary}': ");
        let source = match self.get_property(&configuration, "type")? {
            Value::Undefined => {
                return Err(self.type_error(format!("{prefix}Required member is undefined.")));
            }
            given => self.coerce_string(given)?,
        };
        if !types.contains(&source.as_str()) {
            return Err(self.type_error(format!(
                "{prefix}The provided value '{source}' is not a valid enum value of type {kinds}."
            )));
        }
        if audio.is_none() && video.is_none() {
            return Err(self.type_error(format!(
                "{failed}The configuration dictionary has neither |video| nor |audio| specified and needs at least one of them."
            )));
        }
        let mut supported = !encrypted;
        for (kind, track) in [("video", &video), ("audio", &audio)] {
            let Some(track) = track else { continue };
            if !track.valid || !(source == "webrtc" || valid_content_type(kind, &track.mime)) {
                return Err(self.type_error(format!(
                    "{failed}The {kind} configuration dictionary is not valid."
                )));
            }
            supported &= !track.hdr
                && names_one_codec(&track.mime)
                && match source.as_str() {
                    "file" => !self.can_play_type(&track.mime).is_empty(),
                    "media-source" => self.stream_type_supported(&track.mime),
                    _ => false,
                };
        }
        let mut entries = vec![
            // no decoder says ahead whether it runs on the gpu
            (
                "powerEfficient".to_string(),
                Value::Bool(supported && video.is_none()),
            ),
            ("smooth".to_string(), Value::Bool(supported)),
            ("supported".to_string(), Value::Bool(supported)),
        ];
        if !encoding {
            entries.push(("keySystemAccess".to_string(), Value::Null));
        }
        Ok(self.object_from_entries(entries))
    }

    fn media_track(
        &mut self,
        configuration: &Value,
        name: &str,
        dictionary: &str,
        failed: &str,
    ) -> Result<Option<Track>, ScriptError> {
        let failed =
            format!("{failed}Failed to read the '{name}' property from 'MediaConfiguration': ");
        let given = self.get_property(configuration, name)?.resolve();
        if matches!(given, Value::Undefined) {
            return Ok(None);
        }
        if is_primitive(&given) {
            return Err(self.type_error(format!(
                "{failed}The provided value is not of type '{dictionary}'."
            )));
        }
        let mut track = Track {
            mime: String::new(),
            valid: true,
            hdr: false,
        };
        for &(member, kind) in if name == "video" { VIDEO } else { AUDIO } {
            let failed =
                format!("{failed}Failed to read the '{member}' property from '{dictionary}': ");
            let value = self.get_property(&given, member)?;
            if matches!(value, Value::Undefined) {
                if matches!(kind, Member::Choice(..)) {
                    continue;
                }
                return Err(self.type_error(format!("{failed}Required member is undefined.")));
            }
            match kind {
                Member::Text => track.mime = self.coerce_string(value)?,
                Member::Number => {
                    self.coerce_number(value)?;
                }
                Member::Finite => {
                    let number = self.coerce_number(value)?;
                    if !number.is_finite() {
                        return Err(self.type_error(format!(
                            "{failed}The provided double value is non-finite."
                        )));
                    }
                    track.valid = number > 0.0;
                }
                Member::Choice(kind, choices) => {
                    let choice = self.coerce_string(value)?;
                    if !choices.contains(&choice.as_str()) {
                        return Err(self.type_error(format!(
                            "{failed}The provided value '{choice}' is not a valid enum value of type {kind}."
                        )));
                    }
                    track.hdr |= member == "hdrMetadataType";
                }
            }
        }
        Ok(Some(track))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_types_name_one_codec_and_nothing_else() {
        for (kind, mime, valid) in [
            ("video", "video/mp4; codecs=\"avc1.42E01E\"", true),
            ("video", "video/mp4", true),
            ("audio", "application/ogg", true),
            ("video", "audio/mp4", false),
            ("video", "video/", false),
            ("video", "video/mp4;", false),
            ("video", "video/mp4; foo=bar", false),
            ("video", "video/mp4; codecs=\"avc1.42E01E", false),
            ("video", "video/mp4; codecs=\"x\"; codecs=\"x\"", false),
        ] {
            assert_eq!(valid_content_type(kind, mime), valid, "{mime}");
        }
        assert!(names_one_codec("audio/mpeg"));
        assert!(!names_one_codec("video/mp4"));
        assert!(!names_one_codec(
            "video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""
        ));
    }

    #[test]
    fn wrong_configurations_are_rejected_with_the_member_at_fault() {
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(Document::new())));
        runtime
            .execute(
                r#"
                const media = navigator.mediaCapabilities;
                const video = { contentType: "video/mp4", width: 1, height: 1, bitrate: 1 };
                const wav = { contentType: 'audio/wav; codecs="1"' };
                (async () => {
                    for (const configuration of [undefined, { type: "file" }, { type: "file", video },
                        { type: "file", video: { ...video, framerate: 0 } }]) {
                        await media.decodingInfo(configuration).catch((error) => console.log(error.message));
                    }
                    for (const type of ["file", "webrtc"]) {
                        console.log(JSON.stringify(await media.decodingInfo({ type, audio: wav })));
                    }
                })();
                "#,
            )
            .expect("the script should run");
        let failed = "Failed to execute 'decodingInfo' on 'MediaCapabilities': ";
        let logs = runtime.logs();
        let expected = [
            format!("{failed}The provided value is not of type 'MediaDecodingConfiguration'."),
            format!(
                "{failed}The configuration dictionary has neither |video| nor |audio| specified and needs at least one of them."
            ),
            format!(
                "{failed}Failed to read the 'video' property from 'MediaConfiguration': Failed to read the 'framerate' property from 'VideoConfiguration': Required member is undefined."
            ),
            format!("{failed}The video configuration dictionary is not valid."),
        ];
        assert_eq!(logs[..4], expected);
        let info = |answer: bool| {
            format!(
                r#"{{"powerEfficient":{answer},"smooth":{answer},"supported":{answer},"keySystemAccess":null}}"#
            )
        };
        assert_eq!(logs[4..], [info(cfg!(feature = "media")), info(false)]);
    }

    #[cfg(feature = "media")]
    #[test]
    fn a_worker_is_told_of_the_formats_its_page_plays() {
        struct Plays;
        impl crate::MediaDecoder for Plays {
            fn open(&self, _: &crate::MediaSource) -> Result<Box<dyn crate::VideoReader>, String> {
                Err("nothing to open".to_string())
            }

            fn can_play(&self, _: &str) -> &'static str {
                "probably"
            }
        }
        let mut resources = ResourceBundle::default();
        let script = br#"navigator.mediaCapabilities.decodingInfo({ type: "media-source", video: {
            contentType: 'video/mp4; codecs="avc1.4D401F"', width: 1280, height: 720, bitrate: 1e6, framerate: 30,
        } }).then((info) => postMessage(info.supported))"#;
        resources
            .insert("/w.js", "text/javascript", script.to_vec())
            .unwrap();
        let mut runtime = ScriptRuntime::with_resources(
            Rc::new(RefCell::new(Document::new())),
            resources,
            AppUrl::parse("https://app.ceri.invalid/").unwrap(),
        );
        runtime.set_media_decoder(Some(Arc::new(Plays)), None);
        runtime.follow_real_time();
        runtime
            .execute("new Worker('/w.js').onmessage = (event) => console.log(event.data)")
            .unwrap();
        let start = std::time::Instant::now();
        while runtime.logs().is_empty() && start.elapsed() < std::time::Duration::from_secs(20) {
            std::thread::sleep(std::time::Duration::from_millis(1));
            runtime.advance_tick(1).unwrap();
            runtime.pump().unwrap();
        }
        assert_eq!(runtime.logs(), ["true"]);
    }
}
