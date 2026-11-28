/// HLS 直播播放列表时间轴（Python 20261125 新增的 `LiveTimeline`）。
///
/// 在跨源切换（jce / bk / engine / device）时维护 MEDIA-SEQUENCE 与
/// DISCONTINUITY-SEQUENCE 单调递增、在切换点插入 `#EXT-X-DISCONTINUITY`、
/// 保留加密 KEY 的 IV、清理 ENDLIST / PLAYLIST-TYPE，替代旧版的
/// `inject_hls_discontinuity` 单点打补丁方案。
#[derive(Default)]
pub struct LiveTimeline {
    pub source: Option<String>,
    offset: i64,
    next_sequence: i64,
    last_first: i64,
    discontinuity_offset: i64,
    last_discontinuity: i64,
    boundary: Option<i64>,
    published_request: f64,
    playlist: String,
    origin: String,
}

pub struct PublishOutcome {
    pub source: String,
    pub playlist: String,
}

impl LiveTimeline {
    /// 对齐 Python `preserve_key_ivs`：identity 格式且缺 IV 的 EXT-X-KEY，
    /// 按首个分片媒体序号补 `IV=0x...`，必要时把 EXT-X-VERSION 升到 2。
    fn preserve_key_ivs(lines: &[String], mut first: i64) -> Vec<String> {
        let mut implicit_key: Option<String> = None;
        let mut added_iv = false;
        let mut result: Vec<String> = Vec::new();
        for line in lines {
            if line.starts_with("#EXT-X-KEY:") {
                let attrs = parse_hls_attrs(line.split_once(':').map(|x| x.1).unwrap_or(""));
                let keyformat = attrs
                    .get("KEYFORMAT")
                    .map(|s| s.trim_matches('"').to_string())
                    .unwrap_or_else(|| "identity".to_string());
                if keyformat == "identity" {
                    implicit_key = None;
                    let method = attrs.get("METHOD").map(|s| s.as_str()).unwrap_or("");
                    if method != "NONE" && !attrs.contains_key("IV") {
                        implicit_key = Some(line.clone());
                        continue;
                    }
                }
            }
            if line.starts_with("#EXTINF:") {
                if let Some(k) = &implicit_key {
                    result.push(format!("{k},IV=0x{first:032x}"));
                    added_iv = true;
                }
                first += 1;
            }
            result.push(line.clone());
        }
        if added_iv {
            let version_idx = result.iter().position(|s| s.starts_with("#EXT-X-VERSION:"));
            match version_idx {
                None => result.insert(1, "#EXT-X-VERSION:2".to_string()),
                Some(i) => {
                    if result[i] == "#EXT-X-VERSION:1" {
                        result[i] = "#EXT-X-VERSION:2".to_string();
                    }
                }
            }
        }
        result
    }

    /// 对齐 Python `publish`：返回 (source, playlist)。
    pub fn publish(
        &mut self,
        source: &str,
        playlist: &str,
        started: f64,
        origin: &str,
    ) -> PublishOutcome {
        if started < self.published_request {
            // 旧请求：返回上次已发布列表，仅替换 origin 的代理 URL
            let mut latest = self.playlist.clone();
            if origin != self.origin {
                for path in ["/proxy.ts?=", "/engine_proxy?url="] {
                    let from = format!("\n{}{}", self.origin, path);
                    let to = format!("\n{}{}", origin, path);
                    latest = latest.replace(&from, &to);
                }
            }
            return PublishOutcome {
                source: self.source.clone().unwrap_or_else(|| source.to_string()),
                playlist: latest,
            };
        }
        let lines: Vec<String> = playlist.lines().map(|s| s.trim().to_string()).collect();
        let count = lines.iter().filter(|l| l.starts_with("#EXTINF:")).count();
        if count == 0 {
            return PublishOutcome {
                source: source.to_string(),
                playlist: playlist.to_string(),
            };
        }
        let sequence_tag = "#EXT-X-MEDIA-SEQUENCE:";
        let disc_tag = "#EXT-X-DISCONTINUITY-SEQUENCE:";
        let marker = "#EXT-X-DISCONTINUITY";
        let first = lines
            .iter()
            .find_map(|s| {
                s.strip_prefix(sequence_tag).and_then(|v| v.parse::<i64>().ok())
            })
            .unwrap_or(0);
        let disc_first = lines
            .iter()
            .find_map(|s| s.strip_prefix(disc_tag).and_then(|v| v.parse::<i64>().ok()))
            .unwrap_or(0);
        let switched = self.source.is_some() && (self.source.as_deref() != Some(source) || first < self.last_first);
        if switched {
            self.offset = self.next_sequence - first;
            self.discontinuity_offset = self.last_discontinuity - disc_first;
            let first_uri = lines
                .iter()
                .position(|s| !s.is_empty() && !s.starts_with('#'))
                .unwrap_or(lines.len());
            self.boundary = if lines[..first_uri].iter().any(|s| s == marker) {
                None
            } else {
                Some(first)
            };
        }
        let local_first = first + self.offset;
        let mut disc = disc_first + self.discontinuity_offset;
        if let Some(b) = self.boundary {
            if first > b {
                disc += 1;
            }
        }
        let insert_marker = self.boundary == Some(first);
        self.next_sequence = self.next_sequence.max(local_first + count as i64);
        self.last_first = first;
        let marker_count = lines.iter().filter(|s| s.as_str() == marker).count() as i64
            + i64::from(insert_marker);
        self.last_discontinuity = self.last_discontinuity.max(disc + marker_count);

        let mut out_lines: Vec<String> = lines
            .iter()
            .filter(|s| {
                !s.starts_with(sequence_tag)
                    && !s.starts_with(disc_tag)
                    && !s.starts_with("#EXT-X-PLAYLIST-TYPE:")
                    && s.as_str() != "#EXT-X-ENDLIST"
            })
            .cloned()
            .collect();
        let has_key = playlist.contains("#EXT-X-KEY:");
        if self.offset != 0 && has_key {
            out_lines = Self::preserve_key_ivs(&out_lines, first);
        }
        let mut header: Vec<String> = vec![format!("{sequence_tag}{local_first}")];
        if disc != 0 || playlist.contains(disc_tag) {
            header.push(format!("{disc_tag}{disc}"));
        }
        if insert_marker {
            header.push(marker.to_string());
        }
        out_lines.splice(1..1, header);
        self.source = Some(source.to_string());
        self.published_request = started;
        self.origin = origin.to_string();
        self.playlist = format!("{}\n", out_lines.join("\n"));
        PublishOutcome {
            source: source.to_string(),
            playlist: self.playlist.clone(),
        }
    }
}

/// 解析 HLS 标签属性（`KEY=VALUE` / `KEY="VALUE"`）。
fn parse_hls_attrs(s: &str) -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    let mut rest = s;
    while let Some(pos) = rest.find('=') {
        let key = rest[..pos].trim().to_string();
        let after = &rest[pos + 1..];
        let (value, next) = if let Some(stripped) = after.strip_prefix('"') {
            match stripped.find('"') {
                Some(end) => (stripped[..end].to_string(), &stripped[end + 1..]),
                None => (stripped.to_string(), ""),
            }
        } else {
            match after.find(',') {
                Some(i) => (after[..i].to_string(), &after[i..]),
                None => (after.to_string(), ""),
            }
        };
        if !key.is_empty() {
            m.insert(key, value);
        }
        rest = next.strip_prefix(',').unwrap_or(next);
        if rest.is_empty() {
            break;
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> LiveTimeline {
        LiveTimeline::default()
    }

    #[test]
    fn passthrough_when_no_extinf() {
        let mut tl = t();
        let out = tl.publish("jce", "#EXTM3U\n", 1.0, "http://h");
        assert_eq!(out.playlist, "#EXTM3U\n");
    }

    #[test]
    fn sequence_monotonic_across_sources() {
        let mut tl = t();
        let pl1 = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:6.0,\na.ts\n";
        let o1 = tl.publish("jce", pl1, 1.0, "http://h");
        assert!(o1.playlist.contains("#EXT-X-MEDIA-SEQUENCE:100"));

        // 切源：上游序号倒退到 50，应映射到单调递增
        let pl2 = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:50\n#EXTINF:6.0,\nb.ts\n";
        let o2 = tl.publish("bk", pl2, 2.0, "http://h");
        let seq: i64 = o2
            .playlist
            .lines()
            .find_map(|l| l.strip_prefix("#EXT-X-MEDIA-SEQUENCE:").and_then(|v| v.parse().ok()))
            .unwrap();
        assert!(seq > 100, "seq={seq}");
    }

    #[test]
    fn stale_request_returns_previous() {
        let mut tl = t();
        let pl1 = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:6.0,\na.ts\n";
        let o1 = tl.publish("jce", pl1, 10.0, "http://old");
        let o2 = tl.publish("jce", pl1, 5.0, "http://new");
        assert_eq!(o2.playlist, o1.playlist);
    }

    #[test]
    fn strips_endlist_and_playlist_type() {
        let mut tl = t();
        let pl = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:6.0,\na.ts\n#EXT-X-ENDLIST\n";
        let o = tl.publish("jce", pl, 1.0, "http://h");
        assert!(!o.playlist.contains("#EXT-X-ENDLIST"));
        assert!(!o.playlist.contains("#EXT-X-PLAYLIST-TYPE:"));
    }

    #[test]
    fn discontinuity_inserted_on_switch_boundary() {
        let mut tl = t();
        let pl1 = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:6.0,\na.ts\n";
        let _ = tl.publish("jce", pl1, 1.0, "http://h");
        let pl2 = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:6.0,\nb.ts\n";
        let o2 = tl.publish("bk", pl2, 2.0, "http://h");
        assert_eq!(o2.playlist.matches("#EXT-X-DISCONTINUITY").count(), 1);
    }

    #[test]
    fn key_iv_preserved_on_offset() {
        let mut tl = t();
        // 第一次：first=10，next_sequence 推进到 11
        let pl1 = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:6.0,\na.ts\n";
        let _ = tl.publish("jce", pl1, 1.0, "http://h");
        // 切源且序号倒退到 5：offset = 11 - 5 = 6 != 0，对齐 Python
        // `if self.offset and '#EXT-X-KEY:' in playlist` 才补 IV
        let pl2 = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:6.0,\nb.ts\n";
        let o2 = tl.publish("bk", pl2, 2.0, "http://h");
        assert!(o2.playlist.contains("IV=0x"), "playlist={}", o2.playlist);
        // IV 按上游首个分片序号 5 生成
        assert!(o2.playlist.contains(&format!("IV=0x{:032x}", 5)), "playlist={}", o2.playlist);
        assert!(o2.playlist.contains("#EXT-X-VERSION:2"));
    }

    #[test]
    fn attrs_parser() {
        let m = parse_hls_attrs("METHOD=AES-128,URI=\"key.bin\",IV=0xabc");
        assert_eq!(m.get("METHOD").map(|s| s.as_str()), Some("AES-128"));
        assert_eq!(m.get("URI").map(|s| s.as_str()), Some("key.bin"));
        assert_eq!(m.get("IV").map(|s| s.as_str()), Some("0xabc"));
    }
}
