# m76-sw performance

3 flights of 60 s (seed 20111118, render distance 9) in Chrome 158.0.8127.38 on the Mac mini/MacBook the sessions run on (web (Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.); median and spread (max − min as % of the median). Row `web-vanilla`, style `vanilla`, shaders `off`, extra `&eager&mute&server-worker`.

| Measure | Median | Spread |
|---|---|---|
| average_fps | 60.00 | 0.0% |
| chunk_generation_ms | 0.00 | 0.0% |
| chunks_generated | 0.00 | 0.0% |
| chunks_meshed | 0.00 | 0.0% |
| cpu_acquire_ms | 0.03 | 13.2% |
| cpu_chunks_ms | 1.47 | 20.6% |
| cpu_draw_ms | 0.95 | 14.6% |
| cpu_egui_ms | 0.10 | 10.2% |
| cpu_encode_ms | 0.44 | 7.9% |
| cpu_game_ms | 0.36 | 13.5% |
| cpu_present_ms | 0.02 | 7.3% |
| cpu_submit_ms | 0.05 | 1.2% |
| frames | 3601.00 | 0.0% |
| frames_over_33ms | 0.00 | 0.0% |
| frames_over_50ms | 0.00 | 0.0% |
| gpu_hand_ms | 1.58 | 1.5% |
| gpu_total_ms | 3.80 | 1.6% |
| gpu_ui_ms | 1.54 | 1.3% |
| gpu_world_ms | 3.73 | 1.6% |
| light_mesh_ms | 0.00 | 0.0% |
| memory_mib | 713.25 | 0.0% |
| missed_frame_pct | 0.00 | 0.0% |
| one_percent_low_fps | 53.19 | 0.0% |
| refresh_hz | 60.00 | 0.0% |
| worst_frame_ms | 19.40 | 18.6% |
| worst frame over all runs (ms) | 23.00 | |
