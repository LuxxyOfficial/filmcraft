use super::{Align2, Arc, Color32, FilmcraftApp, ItemId, Rect, Tick, Tokens, TrackItem, pos2, vec2};

/// The height of a clip's waveform for a clip body `body_height` tall: the lower part of a tall clip,
/// under the name strip; the whole clip on a compact track (under 50 points), where a share of it
/// would be too small to read and the name is drawn over the waveform.
pub(super) fn waveform_zone_height(body_height: f32) -> f32 {
    if body_height < 50.0 { (body_height - 2.0).max(8.0) } else { (body_height * 0.42).max(8.0) }
}

pub(super) fn draw_waveform(app: &mut FilmcraftApp, p: &egui::Painter, body: Rect, it: &TrackItem, col: Color32) {
    // the stretch of the source this clip plays: all a very long source has peaks made for
    let (a, b) = (it.source_time_at(it.start), it.source_time_at(it.start + it.duration));
    let Some(peaks) = request_peaks(app, it.item, it.audio_stream, (a.min(b), a.max(b))) else { return };
    let pkey = (it.item, it.audio_stream);
    let spp = 256.0;
    let sr = 48_000.0;
    let zone_h = waveform_zone_height(body.height());
    let area = Rect::from_min_max(pos2(body.min.x + 1.0, body.max.y - zone_h - 1.0), pos2(body.max.x - 1.0, body.max.y - 1.0));
    let clip = p.clip_rect().intersect(area);
    if clip.width() <= 0.0 {
        return;
    }
    let key = Arc::as_ptr(&peaks) as usize;
    let peak = match app.tl.peak_max.get(&pkey) {
        Some(&(k, v)) if k == key => v,
        _ => {
            let v = peaks.iter().fold(0f32, |m, (a, b)| m.max(a.abs()).max(b.abs()));
            app.tl.peak_max.insert(pkey, (key, v));
            v
        }
    };
    let gain = waveform_display_gain(peak, it.gain_db);
    let dynamic = app.ui.extras.dynamic_waveforms;
    let mut mesh = egui::Mesh::default();
    let dur_px = body.width().max(1.0);
    for x in (clip.min.x.floor() as i32)..(clip.max.x.ceil() as i32) {
        let f0 = (x as f32 - body.min.x) / dur_px;
        let f1 = (x as f32 + 1.0 - body.min.x) / dur_px;
        let t0 = it.start + Tick((it.duration.0 as f64 * f0 as f64) as i64);
        let t1 = it.start + Tick((it.duration.0 as f64 * f1 as f64) as i64);
        let s0 = (it.source_time_at(t0).seconds() * sr / spp) as usize;
        let s1 = ((it.source_time_at(t1).seconds() * sr / spp) as usize).max(s0 + 1);
        let mut m = 0f32;
        for (a, b) in peaks.iter().skip(s0).take(s1 - s0) {
            m = m.max(a.abs()).max(b.abs());
        }
        // as in Premiere, the waveform shows the clip's Volume
        m *= crate::panels::timeline_volume::gain_at(it, t0);
        // View ▸ Dynamic Audio Waveforms (default): logarithmic scale, −48 dB → 0, 0 dB → full;
        // off: linear amplitude
        let h = if dynamic {
            let db = 20.0 * (m * gain).max(1e-5).log10();
            ((db + 48.0) / 48.0).clamp(0.0, 1.0) * area.height()
        } else {
            (m * gain).clamp(0.0, 1.0) * area.height()
        };
        if h > 0.3 {
            mesh.add_colored_rect(Rect::from_min_max(pos2(x as f32, area.max.y - h), pos2(x as f32 + 1.0, area.max.y)), col);
        }
    }
    p.add(mesh);
    // channel label box
    let cb = Rect::from_min_size(pos2(body.min.x + 3.0, body.max.y - 11.0), vec2(8.0, 9.0));
    if body.width() > 30.0 {
        p.rect_filled(cb, 1.0, Color32::from_black_alpha(160));
        p.text(cb.center(), Align2::CENTER_CENTER, "1", Tokens::ui(7.5), Color32::from_rgb(0xd9, 0xd9, 0xd9));
    }
}

/// Display gain for a clip's waveform: clip gain, plus normalisation of the source to full scale
/// so quiet recordings stay readable, but by at most +12 dB, so a near-silent track (room tone at
/// −50 dBFS, a silent film's empty audio stream) does not look like a loud one.
pub(super) fn waveform_display_gain(source_peak: f32, clip_gain_db: f64) -> f32 {
    const MAX_BOOST: f32 = 3.981_072; // +12 dB
    let boost = (1.0 / source_peak.max(1e-9)).min(MAX_BOOST);
    filmcraft_render::audio::db_to_gain(clip_gain_db) * boost
}

/// A key that changes when the sound of sequence `item` does: its audio segments (clips,
/// transitions, mixer state; see `filmcraft_render::preview::audio_segments`) and its length.
fn sequence_audio_key(project: &filmcraft_project::Project, item: ItemId) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for seg in filmcraft_render::preview::audio_segments(project, item) {
        (seg.first_sample, seg.samples, seg.hash).hash(&mut h);
    }
    project.sequence(item).map(|q| (q.duration().0, q.settings.sample_rate)).hash(&mut h);
    h.finish()
}

/// Waveform peaks of a nested sequence's mix, in the same form as a media item's (min, max per
/// 256 samples at 48 kHz). They are mixed in the background, and again whenever the sequence's
/// sound changes; until the new ones are ready the old ones stay on show.
fn request_sequence_peaks(app: &mut FilmcraftApp, item: ItemId) -> Option<Arc<Vec<(f32, f32)>>> {
    let revision = app.session.revision;
    let key = match app.tl.seq_keys_seen.get(&item) {
        Some(&(rev, key)) if rev == revision => key,
        _ => {
            let key = sequence_audio_key(&app.session.project, item);
            app.tl.seq_keys_seen.insert(item, (revision, key));
            key
        }
    };
    let pkey = (item, 0);
    let have = app.tl.peaks.lock().unwrap_or_else(|e| e.into_inner()).get(&pkey).cloned();
    let current = app.tl.seq_peak_keys.lock().unwrap_or_else(|e| e.into_inner()).get(&item) == Some(&key);
    if current && have.is_some() {
        return have;
    }
    {
        let mut pend = app.tl.peaks_pending.lock().unwrap_or_else(|e| e.into_inner());
        if pend.contains(&pkey) {
            return have;
        }
        pend.push(pkey);
    }
    let (peaks, keys, pending) = (app.tl.peaks.clone(), app.tl.seq_peak_keys.clone(), app.tl.peaks_pending.clone());
    let project = app.session.project.clone();
    let provider = app.session.media.provider(project.clone(), app.session.services.clone());
    let run = move || {
        // a panic in the mix must not take the app down with it, nor leave the item pending for good
        let mixed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let seq = project.sequence(item)?;
            let sr = seq.settings.sample_rate.max(1);
            // one peak per 256 samples at 48 kHz, whatever the sequence's own rate
            let bucket = ((256u64 * sr as u64) / 48_000).max(1) as usize;
            let total = seq.duration().to_units_floor(sr as i64).max(0).min(MAX_PEAKS.saturating_mul(bucket) as i64) as usize;
            let chunk = (bucket * 750).max(1);
            let mut out = Vec::with_capacity((total / bucket + 1).min(INITIAL_PEAKS));
            let mut s = 0usize;
            while s < total {
                let n = chunk.min(total - s);
                let buf = filmcraft_render::audio::mix_sequence(&project, seq, s as i64, n, &provider);
                let ch = buf.channels.first()?;
                for c in ch.chunks(bucket) {
                    let (lo, hi) = c.iter().fold((0f32, 0f32), |(l, h), v| (l.min(*v), h.max(*v)));
                    out.push((lo, hi));
                }
                s += n;
            }
            Some(out)
        }));
        if let Ok(Some(out)) = mixed {
            peaks.lock().unwrap_or_else(|e| e.into_inner()).insert(pkey, Arc::new(out));
            keys.lock().unwrap_or_else(|e| e.into_inner()).insert(item, key);
        }
        pending.lock().unwrap_or_else(|e| e.into_inner()).retain(|i| *i != pkey);
    };
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(run);
    #[cfg(target_arch = "wasm32")]
    run();
    have
}

/// Most peaks one waveform keeps (16 Mi pairs, 128 MiB: over 24 hours of audio), and how many it
/// reserves up front. The length comes from the project or the file's header, so it must not
/// size an allocation.
const MAX_PEAKS: usize = 1 << 24;
const INITIAL_PEAKS: usize = 1 << 16;

/// Min/max peaks (one per 256 samples at 48 kHz) of audio stream `stream` of `src`, `dur` long.
pub(super) fn source_peaks(src: &dyn filmcraft_media::MediaSource, stream: usize, dur: Tick) -> Vec<(f32, f32)> {
    let sr = 48_000u32;
    // clamp in i64 before narrowing, and saturate so the limit itself fits a 32-bit usize
    let total = dur.to_units_floor(sr as i64).max(0).min(MAX_PEAKS.saturating_mul(256) as i64) as usize;
    let mut out = Vec::with_capacity((total / 256 + 1).min(INITIAL_PEAKS));
    let chunk = 48_000 * 4;
    let mut s = 0usize;
    while s < total {
        let n = chunk.min(total - s);
        match src.audio_stream(stream, s as i64, n, sr) {
            Ok(buf) => {
                let ch = buf.channels.first().cloned().unwrap_or_default();
                for c in ch.chunks(256) {
                    let (lo, hi) = c.iter().fold((0f32, 0f32), |(l, h), v| (l.min(*v), h.max(*v)));
                    out.push((lo, hi));
                }
            }
            Err(_) => break,
        }
        s += n;
    }
    out
}

/// Sources longer than this get peaks only for the stretches the timeline plays (and the source
/// monitor shows), not the whole file: scanning the audio of a six-hour, 87 GB recording read all
/// of it from the disk, and starved the preview of reads.
pub(super) const WHOLE_SCAN_MAX: Tick = Tick(filmcraft_time::TICKS_PER_SECOND * 20 * 60);
/// Audio read either side of a stretch, so a slight trim does not wait for new peaks.
const SPAN_PAD_SECONDS: i64 = 5;

/// Fill `out` (min, max per 256 samples at 48 kHz, index = bucket from the start of the source)
/// for source samples `from..to`, growing it with silence as needed.
pub(super) fn source_peaks_span(src: &dyn filmcraft_media::MediaSource, stream: usize, from: usize, to: usize, out: &mut Vec<(f32, f32)>) {
    let sr = 48_000u32;
    let to = to.min(MAX_PEAKS.saturating_mul(256));
    let chunk = 48_000 * 4;
    let mut s = from - from % 256;
    while s < to {
        let n = chunk.min(to - s);
        match src.audio_stream(stream, s as i64, n, sr) {
            Ok(buf) => {
                let ch = buf.channels.first().cloned().unwrap_or_default();
                for (k, c) in ch.chunks(256).enumerate() {
                    let at = s / 256 + k;
                    if out.len() <= at {
                        out.resize(at + 1, (0.0, 0.0));
                    }
                    out[at] = c.iter().fold((0f32, 0f32), |(l, h), v| (l.min(*v), h.max(*v)));
                }
            }
            Err(_) => break,
        }
        s += n;
    }
}

/// Waveform peaks of audio stream `stream` of `item` (a clip's `audio_stream`), at least for the
/// stretch `span` of the source. A source of up to [`WHOLE_SCAN_MAX`] is scanned whole; of a
/// longer one only the stretches asked for are, and the rest of the peaks stay silent.
pub(crate) fn request_peaks(app: &mut FilmcraftApp, item: ItemId, stream: usize, span: (Tick, Tick)) -> Option<Arc<Vec<(f32, f32)>>> {
    if app.session.project.sequence(item).is_some() {
        return request_sequence_peaks(app, item);
    }
    let pkey = (item, stream);
    let have = app.tl.peaks.lock().unwrap_or_else(|e| e.into_inner()).get(&pkey).cloned();
    // No source: try again on a later frame instead of leaving the item pending forever.
    let src = app.session.source(item)?;
    let dur = src.info().duration;
    let long = dur > WHOLE_SCAN_MAX;
    // the buckets wanted: all of a short source, the padded stretch of a long one
    let sr = 48_000i64;
    let lo = (span.0.to_units_floor(sr) - SPAN_PAD_SECONDS * sr).max(0) as usize / 256;
    let hi = ((span.1.to_units_floor(sr) + SPAN_PAD_SECONDS * sr).max(0) as usize).min(dur.to_units_floor(sr).max(0) as usize).div_ceil(256).max(lo);
    if !long {
        if have.is_some() {
            return have;
        }
    } else if have.is_some() {
        let covered = app.tl.peak_spans.lock().unwrap_or_else(|e| e.into_inner()).get(&pkey).is_some_and(|v| v.iter().any(|&(a, b)| a <= lo && hi <= b));
        if covered {
            return have;
        }
    }
    {
        let mut pend = app.tl.peaks_pending.lock().unwrap_or_else(|e| e.into_inner());
        if pend.contains(&pkey) {
            return have;
        }
        pend.push(pkey);
    }
    let peaks = app.tl.peaks.clone();
    let pending = app.tl.peaks_pending.clone();
    let spans = app.tl.peak_spans.clone();
    let base = have.clone();
    let run = move || {
        let started = std::time::Instant::now();
        let out = if long {
            let mut out = base.map(|b| (*b).clone()).unwrap_or_default();
            source_peaks_span(&*src, stream, lo * 256, hi * 256, &mut out);
            let mut sp = spans.lock().unwrap_or_else(|e| e.into_inner());
            let v = sp.entry(pkey).or_default();
            v.push((lo, hi));
            v.sort_unstable();
            let mut merged: Vec<(usize, usize)> = Vec::new();
            for &(a, b) in v.iter() {
                match merged.last_mut() {
                    Some(l) if a <= l.1 => l.1 = l.1.max(b),
                    _ => merged.push((a, b)),
                }
            }
            *v = merged;
            out
        } else {
            source_peaks(&*src, stream, dur)
        };
        log::info!(
            "waveform peaks for item {} stream {stream}: {} s of a {} s source in {:.1} s",
            item.0,
            (hi - lo) * 256 / 48_000,
            dur.seconds() as i64,
            started.elapsed().as_secs_f64()
        );
        peaks.lock().unwrap_or_else(|e| e.into_inner()).insert(pkey, Arc::new(out));
        pending.lock().unwrap_or_else(|e| e.into_inner()).retain(|i| *i != pkey);
    };
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(run);
    #[cfg(target_arch = "wasm32")]
    run();
    have
}

#[cfg(test)]
mod tests {
    use super::*;
    use filmcraft_media::Generator;
    use filmcraft_media::generators::GeneratorSource;
    use filmcraft_time::FrameRate;

    #[test]
    fn a_source_claiming_an_absurd_duration_does_not_size_the_peak_buffer() {
        // a color matte has no audio, so the read stops at once; the duration is what must not allocate
        let src = GeneratorSource::new(Generator::ColorMatte { color: [0.0; 4] }, 16, 16, FrameRate::FPS_24, Tick(i64::MAX / 8));
        assert!(source_peaks(&src, 0, Tick(i64::MAX / 8)).len() <= MAX_PEAKS);
    }

    /// Audio that is loud in the first second of every minute, and a log of what was read.
    struct Bursts {
        info: filmcraft_media::MediaInfo,
        reads: std::sync::Mutex<Vec<(i64, usize)>>,
    }
    impl filmcraft_media::MediaSource for Bursts {
        fn info(&self) -> &filmcraft_media::MediaInfo {
            &self.info
        }
        fn video_frame(&self, _: filmcraft_media::FrameRequest) -> filmcraft_media::Result<Arc<filmcraft_frame::VideoFrame>> {
            Err(filmcraft_media::MediaError::Unsupported("video".into()))
        }
        fn audio(&self, start: i64, frames: usize, rate: u32) -> filmcraft_media::Result<filmcraft_frame::AudioBuffer> {
            self.audio_stream(0, start, frames, rate)
        }
        fn audio_stream(&self, _: usize, start: i64, frames: usize, rate: u32) -> filmcraft_media::Result<filmcraft_frame::AudioBuffer> {
            self.reads.lock().unwrap().push((start, frames));
            let ch = (0..frames as i64).map(|i| if (start + i) % (60 * 48_000) < 48_000 { 0.5 } else { 0.0 }).collect();
            Ok(filmcraft_frame::AudioBuffer { sample_rate: rate, channels: vec![ch] })
        }
    }

    #[test]
    fn peaks_of_a_stretch_of_a_long_source_read_only_that_stretch() {
        let info = filmcraft_media::MediaInfo {
            name: "long".into(),
            kind: filmcraft_media::MediaKind::Movie,
            duration: Tick(filmcraft_time::TICKS_PER_SECOND * 6 * 3600),
            video: None,
            audio_streams: Vec::new(),
            container: String::new(),
            start_timecode: None,
            file_size: None,
        };
        let src = Bursts { info, reads: Default::default() };
        let mut out = Vec::new();
        // the 30 s from the five-hour mark, which holds the loud start of a minute (hour 5 = minute 300)
        let from = 5 * 3600 * 48_000usize;
        source_peaks_span(&src, 0, from, from + 30 * 48_000, &mut out);
        let read: i64 = src.reads.lock().unwrap().iter().map(|r| r.1 as i64).sum();
        assert!(read <= 31 * 48_000, "{read} samples were read for 30 s of peaks");
        assert!(src.reads.lock().unwrap().iter().all(|r| r.0 >= from as i64), "nothing before the stretch is read");
        let first = from / 256;
        assert!(out[first].1 > 0.4, "the burst is where it belongs");
        assert!(out[..first].iter().all(|p| *p == (0.0, 0.0)), "everything before the stretch stays silent");
        assert!(out.len() <= first + 30 * 48_000 / 256 + 1);
    }
}
