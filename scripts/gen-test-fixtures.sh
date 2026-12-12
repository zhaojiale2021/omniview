#!/bin/bash
# Generate the /tmp test media fixtures required by `cargo test`.
#
# The unit tests in src/media/ (audio.rs, demux.rs, playback.rs) open these
# files directly by absolute path:
#   /tmp/test_v.mp4     3s video-only   (probe test)
#   /tmp/test_av.mp4    3s A/V          (full pipeline, sync, seek, pause)
#   /tmp/test_av20.mp4  20s A/V 48kHz   (atempo rate tests)
#   /tmp/test_subtitles.mkv  video with SRT and ASS tracks
#   /tmp/test_tracks.mkv  video with two labelled audio tracks
#   /tmp/test_audio.wav   2s audio only
#
# Requires a system `ffmpeg` binary (Ubuntu: `sudo apt install ffmpeg`).
set -e

OUT=/tmp
DUR_AV=3
DUR_AV20=20

echo "Generating $OUT/test_v.mp4 (video only, ${DUR_AV}s)..."
ffmpeg -hide_banner -loglevel error -y \
    -f lavfi -i "testsrc2=size=640x360:rate=30:duration=${DUR_AV}" \
    -c:v libx264 -pix_fmt yuv420p -an \
    "$OUT/test_v.mp4"

echo "Generating $OUT/test_av.mp4 (A/V, ${DUR_AV}s, 48kHz stereo aac)..."
ffmpeg -hide_banner -loglevel error -y \
    -f lavfi -i "testsrc2=size=640x360:rate=30:duration=${DUR_AV}" \
    -f lavfi -i "sine=frequency=440:duration=${DUR_AV}" \
    -c:v libx264 -pix_fmt yuv420p -c:a aac -b:a 128k -shortest \
    "$OUT/test_av.mp4"

echo "Generating $OUT/test_av20.mp4 (A/V, ${DUR_AV20}s, 48kHz stereo aac)..."
ffmpeg -hide_banner -loglevel error -y \
    -f lavfi -i "testsrc2=size=640x360:rate=30:duration=${DUR_AV20}" \
    -f lavfi -i "sine=frequency=440:duration=${DUR_AV20}" \
    -c:v libx264 -pix_fmt yuv420p -c:a aac -b:a 128k -shortest \
    "$OUT/test_av20.mp4"

echo "Generating $OUT/test_subtitles.mkv (video with three text subtitle tracks)..."
printf '1\n00:00:00,500 --> 00:00:01,500\nFirst track\n' > "$OUT/omniview-test-sub-a.srt"
printf '1\n00:00:01,000 --> 00:00:02,000\nSecond track\n' > "$OUT/omniview-test-sub-b.srt"
cat > "$OUT/omniview-test-sub-c.ass" <<'EOF'
[Script Info]
ScriptType: v4.00+
[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1
[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.50,0:00:02.00,Default,,0,0,0,,{\i1}Styled{\i0}\NSubtitle, with comma
EOF
ffmpeg -hide_banner -loglevel error -y \
    -i "$OUT/test_v.mp4" -i "$OUT/omniview-test-sub-a.srt" -i "$OUT/omniview-test-sub-b.srt" \
    -i "$OUT/omniview-test-sub-c.ass" \
    -map 0:v -map 1:s -map 2:s -map 3:s -metadata:s:s:0 language=eng -metadata:s:s:1 language=zho \
    -c:v copy -c:s copy "$OUT/test_subtitles.mkv"
rm -f "$OUT/omniview-test-sub-a.srt" "$OUT/omniview-test-sub-b.srt" "$OUT/omniview-test-sub-c.ass"

echo "Generating $OUT/test_tracks.mkv (video with two audio tracks)..."
ffmpeg -hide_banner -loglevel error -y \
    -i "$OUT/test_av.mp4" -f lavfi -i "sine=frequency=880:duration=${DUR_AV}" \
    -map 0:v -map 0:a -map 1:a -c:v copy -c:a aac -shortest \
    -metadata:s:a:0 language=eng -metadata:s:a:0 title=Original \
    -metadata:s:a:1 language=zho -metadata:s:a:1 title=Commentary \
    "$OUT/test_tracks.mkv"

echo "Generating $OUT/test_audio.wav (audio only, 2s)..."
ffmpeg -hide_banner -loglevel error -y \
    -f lavfi -i "sine=frequency=440:duration=2" \
    -c:a pcm_s16le "$OUT/test_audio.wav"

echo "Done. Fixtures ready for 'cargo test':"
ls -la "$OUT"/test_*.mp4
ls -la "$OUT/test_subtitles.mkv"
ls -la "$OUT/test_tracks.mkv"
ls -la "$OUT/test_audio.wav"
