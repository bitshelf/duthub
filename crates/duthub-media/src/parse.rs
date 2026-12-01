//! Pure parsing helpers for `FFmpeg` `DirectShow` / V4L2 / ALSA device listings.

/// One video device discovered from `FFmpeg` `DirectShow` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoDevice {
    pub name: String,
    pub endpoint: Option<String>,
}

/// Extract `DirectShow` `(video)` devices together with their optional Alternative name endpoints.
#[must_use]
pub fn directshow_video_devices(output: &str) -> Vec<VideoDevice> {
    let mut devices: Vec<VideoDevice> = Vec::new();
    let mut video_pending = false;
    for line in output.lines() {
        if line.trim_end().ends_with("(video)") {
            if let Some((name, _)) = line
                .split_once('"')
                .and_then(|(_, tail)| tail.split_once('"'))
            {
                devices.push(VideoDevice {
                    name: name.into(),
                    endpoint: None,
                });
                video_pending = true;
            }
        } else if std::mem::take(&mut video_pending)
            && let Some((_, tail)) = line.split_once("Alternative name \"")
            && let Some((endpoint, _)) = tail.split_once('"')
            && let Some(device) = devices.last_mut()
        {
            device.endpoint = Some(endpoint.to_owned());
        }
    }
    devices
}

/// Resolve a configured `DirectShow` name or alternative endpoint to a unique endpoint string.
pub fn video_endpoint<'a>(devices: &'a [VideoDevice], configured: &str) -> Result<&'a str, String> {
    let configured = configured.trim();
    let mut matches = devices.iter().filter(|device| {
        device.name.eq_ignore_ascii_case(configured)
            || device
                .endpoint
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(configured))
    });
    let Some(device) = matches.next() else {
        return Err(format!("capture video device not found: {configured}"));
    };
    if matches.next().is_some() {
        return Err(format!(
            "capture video device name is ambiguous (multiple devices share '{configured}'); bind by alternative endpoint"
        ));
    }
    Ok(device.endpoint.as_deref().unwrap_or(&device.name))
}

/// Extract sorted, deduplicated video or audio device identifiers from FFmpeg/V4L2 output.
#[must_use]
pub fn detected_devices(output: &str, audio: bool) -> Vec<String> {
    let mut devices = Vec::new();
    for line in output.lines() {
        let kind = if audio { "(audio)" } else { "(video)" };
        if line.trim_end().ends_with(kind)
            && let Some((_, tail)) = line.split_once('"')
            && let Some((label, _)) = tail.split_once('"')
        {
            devices.push(label.to_owned());
        } else if !audio && let Some(list) = line.strip_prefix("V4L2: ") {
            devices.extend(
                list.split(['、', ','])
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .map(str::to_owned),
            );
        } else if audio
            && line.contains(": capture")
            && let Some((address, _)) = line.split_once(':')
            && let Some((card, device)) = address.split_once('-')
            && let (Ok(card), Ok(device)) =
                (card.trim().parse::<u32>(), device.trim().parse::<u32>())
        {
            devices.push(format!("hw:{card},{device}"));
        }
    }
    devices.sort();
    devices.dedup();
    devices
}

/// Build `(display_label, stored_value)` choices for `DirectShow` video devices.
#[must_use]
pub fn directshow_video_choices(output: &str) -> Vec<(String, String)> {
    let videos = directshow_video_devices(output);
    videos
        .iter()
        .enumerate()
        .filter_map(|(index, video)| {
            let same_name = videos
                .iter()
                .filter(|other| other.name.eq_ignore_ascii_case(&video.name))
                .count();
            if same_name > 1 {
                let endpoint = video.endpoint.as_ref()?;
                Some((format!("{} · {}", video.name, index + 1), endpoint.clone()))
            } else {
                Some((video.name.clone(), video.name.clone()))
            }
        })
        .collect()
}

/// Map a stored `DirectShow` endpoint back to a friendly display name when known.
#[must_use]
pub fn directshow_video_display_name(output: &str, configured: &str) -> Option<String> {
    let configured = configured.trim();
    if configured.is_empty() {
        return None;
    }
    let videos = directshow_video_devices(output);
    videos.iter().enumerate().find_map(|(index, video)| {
        let matches_endpoint = video
            .endpoint
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(configured));
        if !matches_endpoint {
            return None;
        }
        let same_name = videos
            .iter()
            .filter(|other| other.name.eq_ignore_ascii_case(&video.name))
            .count();
        if same_name > 1 {
            Some(format!("{} · {}", video.name, index + 1))
        } else {
            Some(video.name.clone())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_directshow_video_devices_and_endpoints() {
        let raw = r#"[dshow @ 0000] "UGREEN 35866" (video)
[dshow @ 0000]   Alternative name "@device_pnp_usb#vid_1234"
[dshow @ 0000] "Microphone" (audio)
"#;
        let devs = directshow_video_devices(raw);
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].name, "UGREEN 35866");
        assert_eq!(
            devs[0].endpoint.as_deref(),
            Some("@device_pnp_usb#vid_1234")
        );
        assert_eq!(
            video_endpoint(&devs, "UGREEN 35866").unwrap(),
            "@device_pnp_usb#vid_1234"
        );
    }

    #[test]
    fn parses_v4l2_and_alsa_devices() {
        let raw = "V4L2: /dev/video0, /dev/video2\n00-00: capture\n";
        assert_eq!(
            detected_devices(raw, false),
            vec!["/dev/video0", "/dev/video2"]
        );
        assert_eq!(detected_devices(raw, true), vec!["hw:0,0"]);
    }
}
