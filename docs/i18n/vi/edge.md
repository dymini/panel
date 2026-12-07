# Dymini Edge

Dymini Edge là reverse proxy Rust chạy độc lập của Dymini Panel. Proxy định tuyến theo hostname và đường dẫn, chuyển tiếp nội dung theo luồng, và hỗ trợ HTTP/1.1, HTTP/2, WebSocket và gRPC đến upstream HTTP/2.

## Dùng thử Dymini Edge Beta

1. Đăng nhập bằng tài khoản quản trị, mở **Hệ thống → Proxy biên** và tìm máy chủ muốn chuyển.
2. Chọn **Dùng thử Dymini Edge** và xác nhận. Máy chủ kiểm tra chứng chỉ và khả năng kết nối tới các upstream qua mạng Docker riêng trước khi chuyển các cổng công khai. Những kết nối đang mở có thể cần kết nối lại.
3. Chờ **Dymini Edge** xuất hiện là proxy đang hoạt động. Mở dashboard và một ứng dụng qua tên miền thường dùng để kiểm tra.

Máy chủ tự khôi phục proxy cũ nếu lần chuyển thất bại. Chọn **Quay về Traefik** để chuyển lại. Với máy chủ từ xa, agent phải đang kết nối và đã cập nhật. Panel lấy image Edge từ manifest của bản phát hành đã ký. Khi phát triển, bạn có thể đặt `DYMINI_PANEL_EDGE_IMAGE` thành tham chiếu image tin cậy kèm digest SHA-256.

Beta hỗ trợ các tuyến HTTP/HTTPS do Panel quản lý, gồm ứng dụng Compose, cache, Basic Auth và Panel Access. Hostname Cloudflare Tunnel tiếp tục dùng origin Rust trên mạng riêng. HTTP/3, router TCP/UDP và listener Traefik tùy chỉnh nằm ngoài phạm vi Beta. Hãy chuyển về Traefik trước khi dùng trình cài đặt để đổi cổng công khai.

Agent có thể đọc trạng thái bằng `get_v1_servers__id__edge_proxy` và yêu cầu chuyển bằng `put_v1_servers__id__edge_proxy`. [Hướng dẫn MCP](mcp.md#switching-the-edge-proxy)

## Kiến trúc hiệu năng & tham số dòng lệnh

Dymini Edge sử dụng kiến trúc **Thread-per-Core**: mỗi luồng CPU được ghim riêng một vòng sự kiện Tokio `current_thread` (tự động tôn trọng cpuset `sched_getaffinity` và giới hạn cgroup v1/v2 của container), đi kèm listener `SO_REUSEPORT`, bản sao route cục bộ theo worker và pool kết nối upstream HTTP/1.1 & HTTP/2 riêng biệt. Luật giới hạn tốc độ (GCRA) và đường dẫn bỏ qua của Dymini Panel Access được đánh giá trực tiếp trong tiến trình mà không tốn vòng gọi HTTP tới panel, đồng thời ticket phiên TLS được giữ nguyên qua các lần tải lại cấu hình.

| Tham số | Mặc định | Mô tả |
| --- | --- | --- |
| `--workers <N>` | Tự động (cgroup/cpuset) | Số luồng worker Thread-per-Core (cũng hỗ trợ `TOKIO_WORKER_THREADS`). |
| `--no-pin` | Tắt | Tắt ghim CPU core trên Linux. |
| `--access-log <MODE>` | `all` nếu bật `edge_access=info`, ngược lại `off` | Chính sách ghi JSON access log không chặn: `all`, `errors`, `sample:N`, hoặc `off`. |
| `--metrics-listen <ADDR>` | Tắt | Cổng HTTP nội bộ cung cấp `/metrics` (Prometheus), `/stats` (JSON histogram HDR `p50`/`p95`/`p99`) và `POST /cache/purge`. |
| `--cache-rules <PATH>` | Tắt | Đường dẫn tới `cache/rules.json` bật L1 HTTP cache 64-shard trong tiến trình (tự tải lại khi tệp thay đổi). |
| `--cache-memory-bytes <N>` | Theo chính sách | Giới hạn trần bộ nhớ (byte) của L1 HTTP cache. |

## Hiệu năng

So sánh bản Linux x86-64 tối ưu của Dymini Edge (Thread-per-Core + PGO, cấu hình `release-edge`) trên Ryzen 5 5500U với bản `v0.25.1` trước đó và Traefik v3.3 trên cùng 2 luồng CPU ghim cứng. Mọi phép đo HTTPS chạy TLS 1.3 với 100% phản hồi HTTP 200 (`err=0`).

| Kịch bản (2 luồng CPU, payload 64 B) | Traefik v3.3 | Dymini Edge v0.25.1 | Dymini Edge (tối ưu) |
| --- | ---: | ---: | ---: |
| HTTPS HTTP/1.1 (`c=32`, tắt log) | 22.124 req/s (p99 4,37 ms) | 38.215 req/s (p99 1,18 ms) | **62.886 req/s (p99 0,65 ms)** |
| HTTPS HTTP/1.1 (`c=32`, bật JSON log pipe) | — | 31.755 req/s (p99 1,43 ms) | **60.820 req/s (p99 0,87 ms)** |
| HTTPS HTTP/2 (`c=32`, tắt log) | 14.658 req/s (p99 5,79 ms) | 32.844 req/s (p99 1,39 ms) | **55.519 req/s (p99 0,77 ms)** |
| HTTPS HTTP/2 (`c=32`, bật JSON log pipe) | — | 29.003 req/s (p99 1,58 ms) | **53.902 req/s (p99 0,88 ms)** |
| HTTPS HTTP/1.1 Basic Auth (bcrypt cost 10, `c=16`) | — | 17 req/s (lỗi 503) | **56.902 req/s (p99 0,38 ms, 0 lỗi)** |
| HTTPS HTTP/1.1 có GCRA rate limit tại chỗ (`c=32`) | — | — | **59.252 req/s (p99 0,66 ms)** |
| HTTPS HTTP/1.1 L1 cache HIT trong tiến trình (`c=32`) | — | — | **107.002 req/s (p99 0,47 ms)** |
| HTTPS HTTP/2 mux L1 cache HIT (`8×16`) | — | — | **274.373 req/s (p99 0,70 ms, 28 MiB RAM)** |
| HTTPS HTTP/2 streaming (`4×32`, payload 256 KiB) | — | 8,00 Gbps (227 MiB RAM) | **8,15 Gbps (85 MiB RAM)** |
| HTTPS HTTP/1.1 mở rộng 4 luồng CPU (`c=64`) | — | 63.488 req/s (p99 1,94 ms) | **99.497 req/s (p99 1,08 ms)** |
