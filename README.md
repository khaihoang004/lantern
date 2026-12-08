# Lantern Stream

Lantern Stream kết hợp máy phát, máy nhận và chia sẻ qua link trong cùng một ứng dụng. Sunshine là tham chiếu cho pipeline Linux, Moonlight cho phía nhận, VDO.Ninja cho trải nghiệm gửi link, và Parsec cho thao tác kết nối nhanh và độ trễ thấp. Bản này dùng API chia sẻ màn hình của trình duyệt và WebRTC.


Hướng desktop cho chơi game dùng **Sunshine làm lõi Máy phát** và **Moonlight Qt làm lõi Máy nhận**. Xem [mốc tích hợp Linux, Windows và macOS cùng phép đo bắt hình](docs/desktop-engines.md). Các lệnh chạy web bên dưới là nguyên mẫu hiện có.

## Chơi từ xa với Sunshine và Moonlight Qt

Trang chính của Lantern quản lý hai engine desktop. Chọn **Bật Máy phát**, cấp quyền bắt màn hình nếu hệ điều hành yêu cầu, rồi dùng **Cài đặt và ghép PIN** để mở cài đặt Sunshine. Trên thiết bị nhận, chọn **Mở Máy nhận** để mở Moonlight Qt. Ghép đôi và phát game trong Moonlight. Có thể thử trên cùng một máy bằng cách chọn **Chỉ máy này**.

Cài Sunshine và Moonlight Qt theo vai trò cần dùng. Nếu executable không có trên PATH hoặc ở vị trí cài phổ biến, truyền đường dẫn khi mở Lantern:

```sh
python3 app.py --open --sunshine /path/to/sunshine --moonlight /path/to/moonlight
```

Trình cài Lantern nhận cùng hai tùy chọn để lưu đường dẫn. Chọn `--mode full`, `--mode host` hoặc `--mode client`:

```sh
python3 install.py --mode full --sunshine /path/to/sunshine --moonlight /path/to/moonlight
```

Launcher Linux dùng menu ứng dụng. Trình cài cũng tạo launcher `.cmd` cho Windows và `.command` cho macOS. Hai nền tảng đó cần kiểm thử trên thiết bị thật. Engine dùng bản cài upstream hoặc đường dẫn đã đăng ký.

## Chế độ trình duyệt

Mở **Chế độ trình duyệt** để dùng pipeline WebRTC hiện có. Đây là đường phát/nhận riêng, chưa xem được phiên Sunshine.

Cần Python 3 và trình duyệt Chromium/Chrome hỗ trợ chia sẻ màn hình. Từ thư mục dự án:

```sh
python3 app.py --open
```

Trên Linux có NVIDIA, **Máy phát** mặc định thử chế độ **Linux native · NVENC**. Khi bấm **Bắt đầu phát**, GNOME hỏi chọn màn hình. Ở phạm vi **Trên máy này**, Lantern mở Máy nhận cục bộ trong cùng giao diện. Ở phạm vi **Mạng LAN**, Máy phát hiển thị địa chỉ và PIN 8 chữ số. Nhập hai thông tin đó vào **Máy nhận** trên thiết bị cùng mạng. PIN có hiệu lực trong hai phút kể từ khi Máy phát sẵn sàng. Hình đi qua XDG Portal, PipeWire, GStreamer NVENC H.264 và WebRTC. Bản xem thử cục bộ tắt tiếng để tránh hồi âm. Chọn **Trình duyệt** để dùng đường phát WebRTC cũ.

Trên Ubuntu, máy phát native dùng `python3-gi`, `gir1.2-gstreamer-1.0`, `gir1.2-gst-plugins-bad-1.0`, `gstreamer1.0-pipewire`, các bộ plugin GStreamer base/good/bad, `gstreamer1.0-nice`, và driver NVIDIA đăng ký được `nvh264enc`. Chế độ Máy nhận vẫn dùng trình duyệt.

Ở chế độ **Trình duyệt**, chọn **Máy phát**, phạm vi và nguồn tiếng, sau đó chọn màn hình, cửa sổ hoặc tab trong hộp thoại của trình duyệt. **Mở máy nhận** để thử trên máy hiện tại hoặc sao chép link cho người xem.

| Phạm vi | Cách kết nối |
| --- | --- |
| **Trên máy này** | Máy phát và máy nhận mở cùng ứng dụng trên localhost. |
| **Mạng LAN** | Khi bắt đầu phát, ứng dụng mở listener cho người xem trên IPv4 của giao diện mạng mặc định. Thiết bị cùng LAN có thể mở link qua trình duyệt hoặc dán link vào Máy nhận. |
| **Qua Internet** | Bật khi máy phát được cấu hình kết nối với relay HTTPS của Lantern Stream. Người xem mở link, rồi WebRTC tìm đường truyền trực tiếp hoặc dùng TURN khi cần. |

Nguồn **Theo nguồn chia sẻ** dùng track tiếng mà trình duyệt cấp. Trên Linux, tiếng toàn hệ thống hoặc tiếng game phụ thuộc trình duyệt, portal và nguồn đã chọn. Chọn **Micro** nếu muốn lấy tiếng mic. Máy nhận mặc định tắt tiếng để trình duyệt cho phát tự động. Bấm **Bật tiếng** để nghe.

Máy phát hoạt động khi bạn giữ tab phát mở. Mỗi phiên có một máy nhận. Dừng phát hoặc đóng tab máy phát sẽ kết thúc capture.

## Ba chế độ cài

Chạy `python3 install.py` để chọn trong menu hoặc ghi rõ chế độ:

```sh
python3 install.py --mode full
python3 install.py --mode host
python3 install.py --mode client
```

- **Đầy đủ** có màn hình phát và màn hình nhập link để nhận.
- **Máy phát** tạo và quản lý phiên. Nó phục vụ trang xem cho người nhận qua link.
- **Máy nhận** nhập link và phát video, âm thanh. Chế độ này chỉ mở giao diện cục bộ, không tạo phiên phát.

Trên Linux, trình cài đặt tạo executable `~/.local/bin/lantern-stream` và mục **Lantern Stream** trong menu ứng dụng Linux. Lệnh `~/.local/bin/lantern-stream --open` mở app trong trình duyệt. Mỗi prefix có một chế độ đang cài. Chạy lại installer để đổi chế độ hoặc dùng `--prefix` riêng để đóng gói từng chế độ.

## Relay Internet

Relay chỉ trao đổi tín hiệu WebRTC. Điểm cuối media vẫn là máy phát và máy nhận. Nếu kết nối trực tiếp bị NAT hoặc firewall chặn, cần TURN để chuyển media. Chia sẻ cục bộ và LAN hoạt động độc lập với relay, Tailscale, Sunshine và Moonlight.

1. Trên máy chủ, chạy `python3 app.py --mode relay --port 4175 --public-origin https://stream.example.com`, với `LANTERN_RELAY_KEY` là khóa mạnh từ 24 ký tự trở lên. Nếu dùng executable đã cài ở chế độ đầy đủ hoặc máy phát, dùng `--relay-server` thay cho `--mode relay`.
2. Đặt reverse proxy HTTPS trước `127.0.0.1:4175` và giữ nguyên HTTP `Host` từ phía trình duyệt. Thiết lập `LANTERN_ICE_SERVERS` trên relay cho STUN/TURN, theo định dạng JSON của WebRTC. Nếu thay cổng giao diện máy phát khỏi 4173, đặt `--publisher-port` trên relay cho khớp.
3. Trên máy phát, đặt `LANTERN_RELAY_KEY` bằng cùng khóa, chạy app với `--relay https://stream.example.com --open` và chọn **Qua Internet** khi phát. Người xem chỉ cần link, không cần khóa quản trị relay.

## Tiếp theo

Thiết kế và kết quả thử đường bắt hình/mã hóa native được ghi trong [Máy phát Linux native](docs/native-linux-sender.md).

- Đo độ trễ đầu-cuối, bitrate, khung hình rớt và độ ổn định trên các máy và đường truyền thật.
- Đánh giá capture PipeWire và mã hóa GPU native trên Linux cho những trường hợp đường WebRTC trong trình duyệt chưa đạt yêu cầu.
- Hoàn thiện phân phối desktop, ghép phiên và điều khiển từ xa theo quyền do máy phát cấp.

Launcher Sunshine ban đầu vẫn nằm trong `scripts/run-sunshine-baseline.sh` để đối chiếu. Các commit tham chiếu ban đầu là [Sunshine](https://github.com/SunshineStream/Sunshine/tree/4126fbef620ea656c08acc30f2e9b6158873756f), [Moonlight Qt](https://github.com/moonlight-stream/moonlight-qt/tree/3311ef3b425c402994c8332787a3fbc399ad0ae4) và [VDO.Ninja](https://github.com/steveseguin/vdo.ninja/tree/53cfbde7f0cc7e04e2b643cdf7d4a6d86172c06e).
