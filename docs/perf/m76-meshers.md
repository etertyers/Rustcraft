# m76-meshers performance

3 flights of 60 s (seed 20111118, render distance 9) in Chrome 158.0.8127.38 on the Mac mini/MacBook the sessions run on (web (Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.); median and spread (max − min as % of the median). Row `web-vanilla`, style `vanilla`, shaders `off`, extra `&eager&mute`.

| Measure | Median | Spread |
|---|---|---|
| average_fps | 59.95 | 0.0% |
| chunk_generation_ms | 0.00 | 0.0% |
| chunks_generated | 0.00 | 0.0% |
| chunks_meshed | 0.00 | 0.0% |
| cpu_acquire_ms | 0.02 | 29.0% |
| cpu_chunks_ms | 0.00 | 55.9% |
| cpu_draw_ms | 0.56 | 44.6% |
| cpu_egui_ms | 0.09 | 32.9% |
| cpu_encode_ms | 0.11 | 41.7% |
| cpu_game_ms | 2.37 | 36.0% |
| cpu_present_ms | 0.02 | 34.1% |
| cpu_submit_ms | 0.05 | 35.5% |
| frames | 3598.00 | 0.0% |
| frames_over_33ms | 1.00 | 0.0% |
| frames_over_50ms | 1.00 | 0.0% |
| gpu_hand_ms | 0.56 | 0.5% |
| gpu_total_ms | 0.60 | 2.8% |
| gpu_ui_ms | 0.49 | 3.4% |
| gpu_world_ms | 0.54 | 2.2% |
| light_mesh_ms | 0.00 | 0.0% |
| memory_mib | 725.50 | 0.0% |
| missed_frame_pct | 0.03 | 100.0% |
| one_percent_low_fps | 53.48 | 0.5% |
| refresh_hz | 60.00 | 0.0% |
| worst_frame_ms | 63.50 | 20.0% |
| worst frame over all runs (ms) | 73.70 | |
