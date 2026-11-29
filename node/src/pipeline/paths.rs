//! Path templates: the tokens an output's path can use, and resolving each
//! leg's path from them when a recording starts.
//!
//! Path templates never overwrite: `{take}` advances, or a template without
//! it gets a `_2` suffix, and a path another active recording holds is
//! refused.

use std::path::PathBuf;

use chrono::{DateTime, Local};

use super::profile::RecordingProfile;
use crate::api::types::PresetOutputInput;

/// Values for the per-recording tokens of a path template.
pub struct PathVars {
    pub source: String,
    pub source_name: String,
    pub node: String,
    pub preset: String,
    pub at: DateTime<Local>,
    /// `{take}`: the first number whose paths don't exist yet.
    pub take: u32,
    /// Appended as `_N` when 2 or more, on templates without `{take}`, so an
    /// existing file (e.g. `{datetime}` within the same second) isn't reused.
    pub suffix: u32,
    /// For `{resolution}` and `{fps}` on an output that matches the source.
    /// `None` until negotiated.
    pub source_resolution: Option<(u32, u32)>,
    pub source_framerate: Option<(u32, u32)>,
    /// Channel count and whether they're positioned; see
    /// [`RecordingProfile::source_audio`].
    pub source_audio: Option<(u32, bool)>,
}

impl PathVars {
    fn expand(&self, template: &str, profile: &RecordingProfile) -> String {
        self.expand_with(template, profile, sanitize)
    }

    /// A slate title from its template: the path tokens as they read, not
    /// made safe for a file name.
    pub fn slate_title(&self, template: &str, output: &str, profile: &RecordingProfile) -> String {
        let title = template
            .replace("{output}", output)
            .replace("{codec}", profile.codec_slug());
        self.expand_with(&title, profile, str::to_string)
    }

    fn expand_with(
        &self,
        template: &str,
        profile: &RecordingProfile,
        clean: fn(&str) -> String,
    ) -> String {
        let at = &self.at;
        let resolution = profile
            .resolution
            .or(self.source_resolution)
            .map_or("source".into(), format_resolution);
        let fps = profile
            .framerate
            .or(self.source_framerate)
            .map_or("source".into(), format_framerate);
        [
            ("{source}", clean(&self.source)),
            ("{source_name}", clean(&self.source_name)),
            ("{node}", clean(&self.node)),
            ("{preset}", clean(&self.preset)),
            ("{date}", at.format("%Y-%m-%d").to_string()),
            ("{time}", at.format("%H%M%S").to_string()),
            ("{datetime}", at.format("%Y%m%d_%H%M%S").to_string()),
            ("{year}", at.format("%Y").to_string()),
            ("{month}", at.format("%m").to_string()),
            ("{day}", at.format("%d").to_string()),
            ("{take}", format!("{:02}", self.take)),
            ("{resolution}", resolution),
            ("{fps}", fps),
        ]
        .iter()
        .fold(template.to_string(), |path, (token, value)| {
            path.replace(token, value)
        })
    }
}

/// Every token a path template can use; anything else in braces is a typo.
const PATH_TOKENS: &[&str] = &[
    "{source}",
    "{source_name}",
    "{node}",
    "{preset}",
    "{output}",
    "{codec}",
    "{resolution}",
    "{fps}",
    "{ext}",
    "{date}",
    "{time}",
    "{datetime}",
    "{year}",
    "{month}",
    "{day}",
    "{take}",
    "{segment}",
];

/// The first `{...}` in a template that isn't a token, which would otherwise
/// end up in the file name as typed.
pub fn unknown_token(template: &str) -> Option<&str> {
    unknown_token_of(template, PATH_TOKENS)
}

/// Like [`unknown_token`], for a slate title: no file name parts.
pub fn unknown_title_token(template: &str) -> Option<&str> {
    let tokens: Vec<&str> = PATH_TOKENS
        .iter()
        .copied()
        .filter(|t| !matches!(*t, "{ext}" | "{segment}"))
        .collect();
    unknown_token_of(template, &tokens)
}

fn unknown_token_of<'a>(template: &'a str, tokens: &[&str]) -> Option<&'a str> {
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let close = open + rest[open..].find('}')?;
        let candidate = &rest[open..=close];
        // A nested `{` starts the next candidate: "{a{date}" checks "{date}".
        if let Some(inner) = candidate[1..].rfind('{') {
            rest = &rest[open + 1 + inner..];
            continue;
        }
        if !tokens.contains(&candidate) {
            return Some(candidate);
        }
        rest = &rest[close + 1..];
    }
    None
}

/// Build every leg's profile and output path, rejecting a format that doesn't
/// parse or two legs that would write the same file. With `vars` `None` (a
/// preset save) per-recording tokens stay unexpanded, so the collision check
/// covers every future recording.
pub fn plan_legs(
    outputs: &[PresetOutputInput],
    vars: Option<&PathVars>,
) -> Result<Vec<(PathBuf, RecordingProfile)>, &'static str> {
    let mut legs: Vec<(PathBuf, RecordingProfile)> = Vec::with_capacity(outputs.len());
    for o in outputs {
        let mut profile = RecordingProfile::from_output(o)?;
        if let Some(v) = vars {
            profile.source_size = v.source_resolution;
            profile.source_rate = v.source_framerate;
            profile.source_audio = v.source_audio;
        }
        let mut path = o
            .path_template
            .replace("{output}", &sanitize(&o.name))
            .replace("{ext}", profile.file_extension())
            .replace("{codec}", profile.codec_slug());
        if let Some((w, h)) = profile.resolution {
            path = path.replace("{resolution}", &format_resolution((w, h)));
        }
        if let Some(fps) = profile.framerate {
            path = path.replace("{fps}", &format_framerate(fps));
        }
        if let Some(v) = vars {
            path = v.expand(&path, &profile);
            // A `{take}` template moves to the next take instead.
            if v.suffix > 1 && !o.path_template.contains("{take}") {
                path = before_extension(&path, &format!("_{}", v.suffix));
            }
        }
        // The leg is known by its first file's path. A leg that only rolls
        // over at `PCM_MAX_FILE` keeps a plain first name (most never reach
        // it) and numbers the files after it.
        if profile.splits() {
            let template = with_segment(&path);
            profile.segment_template = Some(expand_home(&template).to_string_lossy().into_owned());
            path = template;
        } else if profile.reserves_index() {
            profile.segment_template = Some(
                expand_home(&with_segment(&path))
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        let path = expand_home(&path.replace("{segment}", &segment_number(0)));
        if legs.iter().any(|(p, _)| *p == path) {
            return Err(
                "two outputs would write the same file; give each its own path template, \
                        container, or {output} name",
            );
        }
        legs.push((path, profile));
    }
    Ok(legs)
}

/// A name made safe to use as one path component: separators and characters
/// Windows or macOS reject become `-`, and a name Windows reserves for a
/// device gets a `_` in front.
pub(crate) fn sanitize(value: &str) -> String {
    let s: String = value
        .trim()
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '-'
            } else {
                c
            }
        })
        .collect();
    match s.as_str() {
        "" | "." | ".." => "_".into(),
        _ if windows_reserved(&s) => format!("_{s}"),
        _ => s,
    }
}

/// `CON`, `nul.txt`, `Com1.tar.gz`…: Windows opens the device instead,
/// whatever the extension.
fn windows_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    match upper.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        _ => upper
            .strip_prefix("COM")
            .or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9'])),
    }
}

fn format_resolution((w, h): (u32, u32)) -> String {
    format!("{w}x{h}")
}

/// (30, 1) → "30"; (30000, 1001) → "29.97"; (24000, 1001) → "23.976"
fn format_framerate((n, d): (u32, u32)) -> String {
    let s = format!("{:.3}", n as f64 / d as f64);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// `path` with `{segment}` added before the extension, unless it already
/// has one.
fn with_segment(path: &str) -> String {
    if path.contains("{segment}") {
        return path.to_string();
    }
    before_extension(path, "_{segment}")
}

/// `path` with `tag` added to its file name, before the extension (or at the
/// end when there isn't one).
fn before_extension(path: &str, tag: &str) -> String {
    let name_start = path.rfind(['/', '\\']).map_or(0, |i| i + 1);
    match path[name_start..].rfind('.') {
        Some(dot) if dot > 0 => {
            let at = name_start + dot;
            format!("{}{tag}{}", &path[..at], &path[at..])
        }
        _ => format!("{path}{tag}"),
    }
}

/// `{segment}` for the file at `index` (0-based): 001, 002, …
pub fn segment_number(index: u32) -> String {
    format!("{:03}", index + 1)
}

/// `~`, `~/…` or `~\\…` → this node's home directory.
pub fn expand_home(path: &str) -> PathBuf {
    let rest = match path.strip_prefix('~') {
        Some("") => "",
        Some(rest) if rest.starts_with(['/', '\\']) => rest.trim_start_matches(['/', '\\']),
        _ => return PathBuf::from(path),
    };
    match std::env::home_dir() {
        Some(home) => home.join(rest),
        None => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::{ChromaSubsampling, Container, OutputAdvanced, VideoCodec};

    fn leg(name: &str, container: Container, template: &str) -> PresetOutputInput {
        PresetOutputInput {
            name: name.into(),
            codec: VideoCodec::H264,
            container,
            resolution: None,
            framerate: None,
            bitrate_kbps: None,
            chroma: ChromaSubsampling::Yuv420,
            path_template: template.into(),
            preview: false,
            advanced: OutputAdvanced::default(),
        }
    }

    #[test]
    fn finds_unknown_tokens() {
        assert_eq!(unknown_token("~/r/{date}/{source}_{take}.{ext}"), None);
        assert_eq!(unknown_token("~/r/{datetme}.{ext}"), Some("{datetme}"));
        assert_eq!(unknown_token("~/r/{a{date}.{ext}"), None);
        assert_eq!(unknown_token("~/r/{date.{ext}"), None);
        assert_eq!(unknown_token("~/r/{}.mov"), Some("{}"));
        assert_eq!(unknown_token("~/r/plain.mov"), None);
    }

    #[test]
    fn rejects_colliding_paths() {
        let t = "/rec/{source}_{datetime}.{ext}";
        assert!(plan_legs(
            &[leg("a", Container::Mov, t), leg("b", Container::Mov, t)],
            None
        )
        .is_err());
        // Different extensions or output names keep them apart.
        assert!(plan_legs(
            &[leg("a", Container::Mov, t), leg("b", Container::Mkv, t)],
            None
        )
        .is_ok());
        let named = "/rec/{source}_{output}.{ext}";
        assert!(plan_legs(
            &[
                leg("a", Container::Mov, named),
                leg("b", Container::Mov, named)
            ],
            None
        )
        .is_ok());
    }

    #[test]
    fn expands_tokens_and_home() {
        use chrono::TimeZone;
        let vars = PathVars {
            source: "cam1".into(),
            source_name: "HOST (Cam 1/A)".into(),
            node: "n".into(),
            preset: "Edit".into(),
            at: Local.with_ymd_and_hms(2026, 10, 3, 9, 5, 7).unwrap(),
            take: 3,
            suffix: 1,
            source_resolution: Some((1920, 1080)),
            source_framerate: Some((30000, 1001)),
            source_audio: None,
        };
        let template = "~/rec/{year}/{month}/{day}/{source}_{source_name}_{preset}_{time}_{take}_{resolution}@{fps}_{codec}.{ext}";
        let legs = plan_legs(&[leg("a", Container::Mp4, template)], Some(&vars)).unwrap();
        assert_eq!(
            legs[0].0,
            std::env::home_dir()
                .unwrap()
                .join("rec/2026/10/03/cam1_HOST (Cam 1-A)_Edit_090507_03_1920x1080@29.97_h264.mp4")
        );
        // The output's own format wins over the source's.
        let mut scaled = leg("a", Container::Mp4, "/r/{resolution}_{fps}");
        scaled.resolution = Some("1280x720".into());
        scaled.framerate = Some("25".into());
        assert_eq!(
            plan_legs(&[scaled], Some(&vars)).unwrap()[0].0,
            PathBuf::from("/r/1280x720_25")
        );
        // A suffix goes on the file name, and on every file of a split leg.
        let suffixed = PathVars { suffix: 2, ..vars };
        let legs = plan_legs(
            &[leg("a", Container::Mov, "/r.d/{source}.{ext}")],
            Some(&suffixed),
        )
        .unwrap();
        assert_eq!(legs[0].0, PathBuf::from("/r.d/cam1_2.mov"));
        assert_eq!(
            plan_legs(&[leg("a", Container::Mov, "/r.d/x")], Some(&suffixed)).unwrap()[0].0,
            PathBuf::from("/r.d/x_2")
        );
        assert_eq!(expand_home("/abs/~x"), PathBuf::from("/abs/~x"));
        assert_eq!(expand_home("~user/x"), PathBuf::from("~user/x"));
        let home = std::env::home_dir().unwrap();
        assert_eq!(expand_home("~\\Videos\\x"), home.join("Videos\\x"));
        assert_eq!(before_extension("D:\\v1.2\\cam", "_2"), "D:\\v1.2\\cam_2");
        assert_eq!(
            before_extension("D:\\v1.2\\cam.mov", "_2"),
            "D:\\v1.2\\cam_2.mov"
        );
    }

    #[test]
    fn names_split_files() {
        assert_eq!(
            with_segment("/r/{source}.{ext}"),
            "/r/{source}_{segment}.{ext}"
        );
        assert_eq!(with_segment("/r/a.b/name"), "/r/a.b/name_{segment}");
        assert_eq!(with_segment("/r/{segment}/x.mov"), "/r/{segment}/x.mov");
        let mut o = leg("a", Container::Mov, "/r/x.{ext}");
        assert_eq!(
            plan_legs(std::slice::from_ref(&o), None).unwrap()[0].0,
            PathBuf::from("/r/x.mov")
        );
        o.advanced.split_minutes = Some(30);
        let legs = plan_legs(&[o], None).unwrap();
        assert_eq!(legs[0].0, PathBuf::from("/r/x_001.mov"));
        assert_eq!(
            legs[0].1.segment_template.as_deref(),
            Some("/r/x_{segment}.mov")
        );
    }

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize(" a/b:c "), "a-b-c");
        assert_eq!(sanitize(".."), "_");
        assert_eq!(sanitize(""), "_");
        assert_eq!(sanitize("a*b?\"c<>|"), "a-b--c---");
        assert_eq!(sanitize("CON"), "_CON");
        assert_eq!(sanitize("con.txt"), "_con.txt");
        assert_eq!(sanitize("Lpt3"), "_Lpt3");
        assert_eq!(sanitize("COM0"), "COM0");
        assert_eq!(sanitize("Console"), "Console");
    }

    #[test]
    fn formats_framerates() {
        assert_eq!(format_framerate((30, 1)), "30");
        assert_eq!(format_framerate((30000, 1001)), "29.97");
        assert_eq!(format_framerate((24000, 1001)), "23.976");
        assert_eq!(format_framerate((25, 2)), "12.5");
    }
}
