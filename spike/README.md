# spike/

The proof-of-concept written **before** the app, to prove smart-cut works.

- `smartcut-poc.sh` builds a synthetic video with a known 5-second keyframe
  interval, cuts it at deliberately awkward points, re-encodes only the
  boundary pieces, and verifies the result.
- `smartcut-poc2.sh` compares three ways of joining the pieces head to head
  and measures each one.
- `Dockerfile` is a throwaway image with FFmpeg to run them in.
