use crate::timeline::Timeline;
use anyhow::Result;

pub fn export_json(timeline: &Timeline) -> Result<String> {
    let json = serde_json::to_string_pretty(timeline)?;
    Ok(json)
}

/// Upstream auto-editor v1 timeline format: chunks are `[start_frame, end_frame, speed]`
/// triples, where `1.0` keeps a chunk and `99999.0` cuts it out. `start` is the
/// clip offset in seconds relative to the start of `source`.
pub fn export_v1(timeline: &Timeline, start: f64) -> Result<String> {
    let chunks: Vec<(i64, i64, f64)> = timeline
        .chunks
        .iter()
        .map(|chunk| (chunk.start_frame, chunk.end_frame, chunk.speed))
        .collect();
    let timebase = format!(
        "{}/{}",
        timeline.timebase.0.numer(),
        timeline.timebase.0.denom()
    );
    let document = serde_json::json!({
        "version": "1",
        "source": timeline.source_path,
        "timebase": timebase,
        "start": start,
        "chunks": chunks,
    });
    Ok(serde_json::to_string_pretty(&document)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rational::Timebase;
    use crate::timeline::Chunk;

    #[test]
    fn test_json_export() {
        let tl = Timeline::new(
            "sample.mp4".to_string(),
            Timebase::fps_30(),
            60,
            vec![Chunk::new(0, 60, 1.0)],
        );

        let json = export_json(&tl).unwrap();
        assert!(json.contains("\"source_path\": \"sample.mp4\""));
        assert!(json.contains("\"chunks\""));
    }

    #[test]
    fn test_v1_export() {
        let tl = Timeline::new(
            "/tmp/sample.mp4".to_string(),
            Timebase::fps_30(),
            150,
            vec![Chunk::new(0, 60, 1.0), Chunk::new(60, 90, 99999.0)],
        );

        let json = export_v1(&tl, 12.5).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["version"], "1");
        assert_eq!(parsed["source"], "/tmp/sample.mp4");
        assert_eq!(parsed["timebase"], "30/1");
        assert_eq!(parsed["start"], 12.5);
        assert_eq!(parsed["chunks"][0], serde_json::json!([0, 60, 1.0]));
        assert_eq!(parsed["chunks"][1], serde_json::json!([60, 90, 99999.0]));
    }
}
