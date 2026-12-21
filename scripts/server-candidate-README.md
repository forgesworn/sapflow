# Sapflow server for Apple Silicon

This private command-line candidate runs natively on Apple Silicon Macs.
Its ad hoc linker signature has no Apple Developer ID or notarisation.
Keep it on a controlled test Mac. Do not bypass macOS security prompts.
Keep the archive, its external SHA-256 file and a trusted copy of the
expected digest together. Check the digest against your trusted copy before
running any code.

## Verify and start

Run these commands in the private folder containing the archive.

```sh
shasum -a 256 -c SHA256SUMS
tar -xzf sapflow-macos-arm64.tar.gz
cd sapflow-macos-arm64
shasum -a 256 -c SHA256SUMS
codesign --verify --strict ./sapflow
./sapflow --help
```

For an isolated local rehearsal, start on loopback with an empty temporary
directory. The empty environment keeps production callbacks and other
listeners out of the rehearsal. This accepts local publishers without
credentials. Use it only on a trusted single-user machine. Choose unused
ports and check you have over 2 GB free before recording.

```sh
umask 077
rehearsal=$(mktemp -d)
printf 'Temporary recordings in %s\n' "$rehearsal"
env -i PATH="$PATH" \
SAPFLOW_OPEN_PUBLISH=1 \
SAPFLOW_HTTP_ADDR=127.0.0.1:8888 \
SAPFLOW_RTMP_ADDR=127.0.0.1:1935 \
SAPFLOW_SRT_ADDR=127.0.0.1:8890 \
SAPFLOW_RECORDINGS="$rehearsal" \
./sapflow
```

Publish H.264 and AAC to RTMP URL `rtmp://127.0.0.1:1935/live` with
stream key `event-check`. For SRT use
`srt://127.0.0.1:8890?streamid=publish:live/event-check`.
Use one publisher at a time. Open
`http://127.0.0.1:8888/live/event-check/index.m3u8` in an HLS player.
On clean sender shutdown, allow 90 seconds of reconnect grace to expire
before checking the completed MP4. Inspect the recording, keep anything you need and
remove only the temporary rehearsal files you created.

For live use, disable open publishing. Configure credentials or an
authorisation endpoint, encryption for SRT and a trusted TLS front for
RTMP and HTTP. Keep private callback endpoints, secrets and recording
data outside this installation. Preserve the complete recordings directory
including its hidden outbox. The server defaults to deleting recordings
older than seven days. Check `SAPFLOW_RECORD_DELETE_AFTER` and
`SAPFLOW_RECORD_MIN_FREE_GB` before use. Review all environment variables
with `./sapflow --help`.

## Upgrade and recovery

1. Finish active takes, check the last recording and allow the reconnect
   grace period to elapse. Stop the service with SIGTERM or Control-C and
   allow at least ten seconds before a forced stop. A live recording
   interrupted by shutdown stays marked incomplete.
2. Back up the previous binary, configuration and persistent data together.
   Install the verified binary separately. Run only one server against
   the data directory. Keep your existing settings and credentials.
3. Start the new server and check delivery of previously pending recording
   callbacks. Confirm a new local take, inspect the recording and play it
   back before admitting a live audience. If checks fail, stop the new
   binary and preserve new recordings before restoring the backed-up set.
   Test restoration offline before switching back.

A final RTMP AAC receipt confirms sealed media parts only. Delivery is best
effort. Check the actual recording and its callback for durable completion.
For generated MPEG-TS where exact end-of-show video matters, send complete
video PES packets with explicit lengths. An unbounded final video PES has
no dependable end marker and Sapflow omits that final picture.

`BUILD.json` identifies the tested binary and assembly inputs.
`LICENSE` and `THIRD_PARTY_LICENSES.txt` accompany the binary.
