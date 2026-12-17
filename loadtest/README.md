# Load test

Real headless Chrome participants join one room through the real page and
server, for each room size, and report what each one sends, receives and
spends. This is how to validate the mesh limit: in a full mesh every
participant encodes and uploads one stream per other participant and decodes
one from each, so the limit is set by each device's CPU and uplink, not by the
signaling server.

Needs Node 22+ (no npm packages), Chrome, ffmpeg and a release build of the
server (the runner builds it).

```sh
node loadtest/run.mjs                          # N = 2..6, no limits
node loadtest/run.mjs --sizes 2,3,4,5,6,7,8 --cpu 100   # one core per browser
node loadtest/run.mjs --sizes 5 --cpu 100 --screen      # participant 0 shares a screen
```

Options: `--sizes` (comma list), `--warmup` and `--seconds` (per size,
default 15 and 30), `--cpu PERCENT` (systemd CPUQuota per browser; 100 = one
core), `--screen`, `--no-media 0,2` (those participants have no camera or
microphone), `--clip FILE.y4m` (camera input), `--netns`, `--port`.

If a room never fully connects, the runner logs each participant's
connection states; with `VT_LOAD_DEBUG=1` it also logs the negotiation
events of a stuck connection. Slow browsers (`--cpu 50`) are the best way to
shake out negotiation races. `screen-first.mjs` checks that people joining
after a screen share has started receive it.

Every browser runs with `--mute-audio`, so the fake microphones stay silent.

## What it measures

Once a second, from each participant's `RTCPeerConnection.getStats()`:

| column        | meaning                                                                |
|---------------|------------------------------------------------------------------------|
| mesh          | share of samples where the participant had all N-1 peers connected    |
| send fps/kbps/px | median frame rate, bitrate and height of each outgoing video stream |
| cpu-lim, bw-lim | share of samples where the encoder lowered quality for CPU / bandwidth |
| recv fps      | median received frame rate, and its 5th percentile                    |
| recv px p5    | 5th percentile of received video height                                |
| loss, freezes | packet loss on received video; video freezes over the whole window   |
| decode ms     | median decode time per received frame                                  |
| jitter p95    | 95th percentile of received audio jitter                               |
| rtt           | median round trip between peers                                         |
| cores/browser | CPU cores each browser used on average (median, and the busiest one)   |
| machine       | CPU cores the whole machine used                                       |

A size passes when the mesh is complete, received video holds 15 fps and 360p
at the 5th percentile, loss stays under 2% and encoders are CPU-starved in
under 10% of samples (`THRESHOLDS` in `report.mjs`). Raw rows go to
`loadtest/results/`.

## Making it realistic

- **Camera input.** Chrome's built-in fake camera is too easy to encode. By
  default the runner generates a noisy 640x480 test pattern (the size Chrome
  captures for `video: true`); pass a real talking-head clip with `--clip` for
  typical rather than heavy load.
- **CPU.** All browsers share this machine. `--cpu 100` caps each at one core,
  closer to a modest laptop. Headless Chrome on Linux encodes in software;
  phones and Macs use hardware encoders, so join from real devices too and
  compare.
- **Bandwidth.** On one machine bandwidth is unlimited. `netns.sh` puts each
  participant in its own network namespace with a home-style connection:

  ```sh
  sudo loadtest/netns.sh up 6 --up 10mbit --down 50mbit --delay 20ms
  node loadtest/run.mjs --netns --sizes 2,3,4,5,6
  sudo loadtest/netns.sh down 6
  ```

  The runner starts Chrome inside each namespace with `sudo ip netns exec`,
  dropping back to your user; `--cpu` is not applied in that mode.
