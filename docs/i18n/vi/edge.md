# Dymini Edge

Dymini Edge là reverse proxy Rust chạy độc lập của Dymini Panel. Proxy định tuyến theo hostname và đường dẫn, chuyển tiếp nội dung theo luồng, và hỗ trợ HTTP/1.1, HTTP/2, WebSocket và gRPC đến upstream HTTP/2.

## Dùng thử Dymini Edge Beta

1. Đăng nhập bằng tài khoản quản trị, mở **Hệ thống → Proxy biên** và tìm máy chủ muốn chuyển.
2. Chọn **Dùng thử Dymini Edge** và xác nhận. Máy chủ kiểm tra chứng chỉ và khả năng kết nối tới các upstream qua mạng Docker riêng trước khi chuyển các cổng công khai. Những kết nối đang mở có thể cần kết nối lại.
3. Chờ **Dymini Edge** xuất hiện là proxy đang hoạt động. Mở dashboard và một ứng dụng qua tên miền thường dùng để kiểm tra.

Máy chủ tự khôi phục proxy cũ nếu lần chuyển thất bại. Chọn **Quay về Traefik** để chuyển lại. Với máy chủ từ xa, agent phải đang kết nối và đã cập nhật. Panel lấy image Edge từ manifest của bản phát hành đã ký. Khi phát triển, bạn có thể đặt `DYMINI_PANEL_EDGE_IMAGE` thành tham chiếu image tin cậy kèm digest SHA-256.

Beta hỗ trợ các tuyến HTTP/HTTPS do Panel quản lý, gồm ứng dụng Compose, cache, Basic Auth và Panel Access. Hostname Cloudflare Tunnel tiếp tục dùng origin Rust trên mạng riêng. HTTP/3, router TCP/UDP và listener Traefik tùy chỉnh nằm ngoài phạm vi Beta. Hãy chuyển về Traefik trước khi dùng trình cài đặt để đổi cổng công khai.

Agent có thể đọc trạng thái bằng `get_v1_servers__id__edge_proxy` và yêu cầu chuyển bằng `put_v1_servers__id__edge_proxy`. [Hướng dẫn MCP](mcp.md#switching-the-edge-proxy)

## Hiệu năng

Trên Ryzen 5 5500U, mỗi proxy chạy với giới hạn hai vCPU và hai worker, cùng backend Nginx và chứng chỉ TLS. Cache, xác thực và access log được tắt ở cả hai proxy. Số liệu là trung vị của ba lượt đo sáu giây với 32 client đồng thời. Tất cả request trong lượt đo trả về HTTP 200. [Công cụ đo tải](https://github.com/hatoo/oha/releases/tag/v1.17.0)

| Giao thức | Proxy | Request/giây | Độ trễ p99 | CPU | RAM |
| --- | --- | ---: | ---: | ---: | ---: |
| HTTP/1.1 | Traefik | 22.124 | 4,37 ms | 158,9% | 52,6 MiB |
| HTTP/1.1 | Dymini Edge | 37.874 | 1,54 ms | 137,5% | 6,4 MiB |
| HTTP/2 | Traefik | 14.658 | 5,79 ms | 160,8% | 52,1 MiB |
| HTTP/2 | Dymini Edge | 28.760 | 1,83 ms | 150,1% | 7,8 MiB |
