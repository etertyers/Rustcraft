# m76-no-meshers performance

3 flights of 60 s (seed 20111118, render distance 9) in Chrome 158.0.8127.38 on the Mac mini/MacBook the sessions run on (web (Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.); median and spread (max − min as % of the median). Row `web-vanilla`, style `vanilla`, shaders `off`, extra `&eager&mute&no-meshers`.

| Measure | Median | Spread |
|---|---|---|
| average_fps | 59.96 | 0.0% |
| chunk_generation_ms | 0.00 | 0.0% |
| chunks_generated | 0.00 | 0.0% |
| chunks_meshed | 1507.00 | 13.9% |
| cpu_acquire_ms | 0.02 | 14.4% |
| cpu_chunks_ms | 1.80 | 15.5% |
| cpu_draw_ms | 0.59 | 1.7% |
| cpu_egui_ms | 0.07 | 6.4% |
| cpu_encode_ms | 0.27 | 1.8% |
| cpu_game_ms | 1.27 | 8.1% |
| cpu_present_ms | 0.02 | 12.6% |
| cpu_submit_ms | 0.04 | 12.1% |
| frames | 3599.00 | 0.0% |
| frames_over_33ms | 1.00 | 0.0% |
| frames_over_50ms | 1.00 | 0.0% |
| gpu_hand_ms | 1.56 | 0.6% |
| gpu_total_ms | 3.48 | 0.6% |
| gpu_ui_ms | 1.53 | 0.6% |
| gpu_world_ms | 3.42 | 0.6% |
| light_mesh_ms | 4.96 | 0.4% |
| memory_mib | 738.00 | 0.1% |
| missed_frame_pct | 0.03 | 100.0% |
| one_percent_low_fps | 53.48 | 0.0% |
| refresh_hz | 60.00 | 0.0% |
| worst_frame_ms | 63.90 | 15.2% |
| worst frame over all runs (ms) | 71.00 | |
