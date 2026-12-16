<p align="center">
  <img src="assets/icon.svg" alt="Nicord" width="128" height="128">
</p>

<h1 align="center">Nicord</h1>

<p align="center">
  Ứng dụng desktop gọn nhẹ viết bằng Rust để lên lịch gửi tin nhắn Discord tự động (ưu tiên Webhook chính thức).
</p>

<p align="center">
  <img src="https://img.shields.io/badge/made%20with-Rust-orange" alt="Made with Rust">
  <img src="https://img.shields.io/badge/version-v0.1.0-blue" alt="Version v0.1.0">
  <img src="https://img.shields.io/badge/license-MIT-green" alt="License MIT">
</p>

---

## ⚠️ Lưu ý quan trọng trước khi dùng

- **Khuyến nghị dùng chế độ Webhook**: Đây là cách chính thức của Discord, an toàn, hỗ trợ nhiều kênh độc lập và không chạm vào tài khoản cá nhân của bạn.
- **Chế độ Tài khoản (User-token / self-bot)**: Discord **cấm** tự động hóa tài khoản người dùng thường. Dù Nicord có các cơ chế giảm rủi ro (giãn cách, jitter, giới hạn ngày, giờ ngủ, warm-up), không có công cụ nào đảm bảo an toàn tuyệt đối. **Chỉ thử nghiệm bằng tài khoản phụ**, bạn tự chịu trách nhiệm với tài khoản của mình.

---

## Tính năng chính

### Đa kênh & Đích đến (Webhook — Khuyến nghị)
- Mỗi kênh là một **Đích đến** độc lập với cấu hình riêng: tên hiển thị, giới hạn gửi/ngày, khoảng nghỉ tối thiểu, khung giờ yên tĩnh (hỗ trợ qua đêm), thread ID, avatar/username override và tin nhắn mặc định.
- Tự động tạm dừng kênh gặp lỗi liên tiếp mà không ảnh hưởng tới các kênh khác; theo dõi trạng thái sức khỏe webhook và số tin đã gửi trong ngày.
- Một kịch bản có thể gửi đồng thời tới nhiều đích đến.

### Soạn thảo & Nội dung phong phú
- **Xem trước kiểu Discord** theo thời gian thực cùng bộ đếm giới hạn ký tự (chặn trước khi gửi nếu vượt giới hạn Discord).
- **Thư viện mẫu tin**, xoay vòng tin nhắn, **spintax** (ở chế độ Tài khoản) và biến động (`{{date}}`, `{{time}}`, `{{weekday}}`, đếm ngược, bộ đếm tự tăng…).
- **Rich Embeds** (tối đa 10 embed/tin nhắn) với tiêu đề, mô tả, màu sắc, link, ảnh lớn/nhỏ và fields; bảng chọn emoji.
- **Bình chọn (Poll)** theo lịch và **đính kèm tệp** (tối đa 10 tệp/tin nhắn).
- **Chế độ sửa tin nhắn cũ**: cập nhật trực tiếp tin đã gửi trước đó để kênh luôn gọn; tự gửi tin mới nếu tin cũ đã bị xóa.
- **Lấy dữ liệu JSON từ HTTPS API**: URL được mã hóa, lọc theo allowlist host và chặn IP nội bộ (SSRF protection).

### Lập lịch & Điều khiển thông minh
- Hỗ trợ nhiều kiểu lịch: mỗi N giây/phút/giờ, hằng ngày, hằng tuần, một lần (`Once`), hoặc **Cron 5 trường** kèm múi giờ riêng cho từng kịch bản.
- **Xem trước 10 lần chạy tới** ngay trong màn hình soạn thảo và **Lịch gửi sắp tới (7 ngày)** trên Dashboard, hiển thị rõ lý do nếu một lượt sẽ bị bỏ qua.
- **Chống spam & an toàn**: chặn `@everyone` / `@here` mặc định, gửi im lặng (`silent`), nút **Dừng khẩn cấp** luôn sẵn sàng trên thanh bên.

### Theo dõi, Sao lưu & Bảo mật cục bộ
- **Dashboard** với thống kê hôm nay, biểu đồ 7 ngày, trạng thái từng đích đến và báo cáo sức khỏe cấu hình khi mở app.
- **Lịch sử gửi** đầy đủ: lọc theo từ khóa, trạng thái, kịch bản, kênh; xem chi tiết; xóa tin đã gửi (khi xác nhận); xuất CSV; tự động dọn lịch sử cũ theo số ngày cấu hình.
- **Sao lưu & Di chuyển máy**: tự động sao lưu cục bộ định kỳ; xuất/nhập cấu hình ở 3 chế độ (`Portable` có mật khẩu PBKDF2 + AES-256-GCM, `Safe` ẩn bí mật, `Local`).
- **Bảo mật dữ liệu**: bí mật ưu tiên lưu trong OS Keyring (Windows Credential Manager / macOS Keychain / Linux Secret Service) và fallback mã hóa AES-256-GCM.
- **Giao diện native (`eframe`/`egui`)**: nhẹ, khởi động nhanh, giao diện tiếng Việt, hỗ trợ chủ đề Sáng/Tối, 3 cỡ chữ, ghi nhớ vị trí/kích thước cửa sổ, tự khởi động cùng hệ thống và **thu nhỏ xuống System Tray trên Windows**.

---

## Bắt đầu nhanh (Chế độ Webhook)

1. **Tạo Webhook trong Discord**: Chuột phải vào kênh → **Edit Channel** → **Integrations** → **Webhooks** → **New Webhook** → **Copy Webhook URL**.
2. **Thêm Đích đến trong Nicord**: Mở app → chọn chế độ **Webhook** → dán URL vào mục **Đích đến** → bấm **Kiểm tra** và **Lưu**.
3. **Tạo Kịch bản**: Vào **Kịch bản** → soạn nội dung, gắn đích đến, chọn lịch chạy → bấm **Gửi thử** để kiểm tra.
4. **Chạy Engine**: Bấm **Chạy** ở thanh bên. Trên Windows, bạn có thể bật ẩn xuống khay hệ thống (System Tray) trong **Cài đặt** để app chạy nền khi đóng cửa sổ.

---

## Phát triển & Build từ mã nguồn

### Yêu cầu
- Rust toolchain ổn định (`rustup` + `cargo`, edition 2021).
- Trên Linux (nếu build UI `eframe`/`glow`): `libxcb1-dev libxkbcommon-dev libxkbcommon-x11-0 libgl1-mesa-dev libx11-dev`.

### Lệnh kiểm tra chuẩn
```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

### Cấu trúc mã nguồn chính
- [src/app/](file:///d:/Nicord/src/app/mod.rs) — Giao diện `eframe`/`egui` được tách theo màn hình (`mod.rs`, `helpers.rs`, `onboarding.rs`, `dashboard.rs`, `builder.rs`, `destinations.rs`, `logs.rs`, `settings.rs`).
- [src/scheduler.rs](file:///d:/Nicord/src/scheduler.rs) — Vòng lặp lập lịch, hàng đợi gửi, chống ban, retry/429 & dừng khẩn cấp.
- [src/scenario.rs](file:///d:/Nicord/src/scenario.rs) — Mô hình kịch bản, parser Cron 5 trường & tính toán lịch chạy.
- [src/store.rs](file:///d:/Nicord/src/store.rs) — Lưu trữ SQLite (WAL mode) & cấu hình JSON.
- [src/discord.rs](file:///d:/Nicord/src/discord.rs), [src/webhook.rs](file:///d:/Nicord/src/webhook.rs), [src/gateway.rs](file:///d:/Nicord/src/gateway.rs) — Giao tiếp Discord REST, Webhook & Gateway (slash command).
- [src/crypto.rs](file:///d:/Nicord/src/crypto.rs), [src/secret_store.rs](file:///d:/Nicord/src/secret_store.rs), [src/backup.rs](file:///d:/Nicord/src/backup.rs) — Mã hóa, OS Keyring & sao lưu/khôi phục.

### Tài liệu kỹ thuật
- [Kiến trúc hệ thống (ARCHITECTURE.md)](file:///d:/Nicord/docs/ARCHITECTURE.md)
- [Quy tắc cấu hình & Export/Import (CONFIG-RULES.md)](file:///d:/Nicord/docs/CONFIG-RULES.md)
- [Báo cáo Audit hiệu năng & thiếu sót (AUDIT-REPORT.md)](file:///d:/Nicord/docs/AUDIT-REPORT.md)
- [Chính sách bảo mật (SECURITY.md)](file:///d:/Nicord/SECURITY.md)

---

## Giấy phép

Phát hành theo giấy phép [MIT](file:///d:/Nicord/LICENSE).
