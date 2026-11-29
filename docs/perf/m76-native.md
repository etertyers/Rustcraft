# M76 native perf gate, against v1.5.0 measured in the same session

`4ed6fae` and v1.5.0 (`2a88c35`), each built in a clean worktree and measured back to back on the M1 Mac mini (60 Hz): `--perf-test --runs 3`, then `cargo bench`.

| Measure | v1.5.0 | M76 |
|---|---|---|
| average_fps | 81.48 | 81.39 |
| one_percent_low_fps | 47.95 | 48.99 |
| worst_frame_ms | 39.34 | 28.96 |
| chunk_generation_ms | 7.81 | 7.99 |
| light_mesh_ms | 8.27 | 8.31 |
| memory_mib | 715.0 | 711.7 |

| Bench | v1.5.0 | M76 |
|---|---|---|
| generate a chunk | 2.7064 ms | 2.7239 ms |
| generate a nether chunk | 1.3968 ms | 1.4005 ms |
| generate an end chunk | 34.709 µs | 34.634 µs |
| generate an end city chunk | 720.23 µs | 723.57 µs |
| light a chunk | 1.1706 ms | 1.1811 ms |
| mesh a chunk | 2.0939 ms | 2.0716 ms |

Not clearly worse than v1.5.0 beyond its run-to-run spread. The native changes are the `ServerHost` indirection, the byte codecs (not used natively) and the upload queue with no budget natively. Golden hashes unchanged; `cargo test` 1608 passed.
