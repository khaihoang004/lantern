# Lantern Stream

Ứng dụng chia sẻ màn hình, điều khiển từ xa và họp trực tuyến gọn nhẹ dành cho **Windows**, **Linux** và **Android**. Hình ảnh, âm thanh và thao tác điều khiển được truyền trực tiếp có mã hóa giữa các thiết bị với độ trễ thấp, không lưu hay chuyển tiếp nội dung màn hình qua máy chủ trung gian.

## Tính năng nổi bật

- **Kết nối nhanh 1 chạm**: Mở lên là dùng ngay, không bắt buộc đăng nhập tài khoản.
- **Linh hoạt nguồn chia sẻ**: Chọn phát **Toàn màn hình** hoặc một **Cửa sổ ứng dụng** cụ thể.
- **Vào nhanh bằng Mã 9 số hoặc Quét QR**: Hỗ trợ mã 9 số kèm PIN, hoặc giơ camera điện thoại Android quét mã QR hiển thị trên máy tính để vào thẳng phiên làm việc.
- **Phòng họp trực tuyến đa người dùng**: Hỗ trợ các chế độ *Chỉ xem*, *Trình chiếu*, *Điều khiển từ xa*, chat nhóm, phòng chờ duyệt và khóa phòng.
- **Riêng tư & Bảo mật**: Dữ liệu hình ảnh/âm thanh đi trực tiếp giữa các thiết bị; các tích hợp ngoài (Tailscale, mở cổng router, tự động kiểm tra cập nhật) đều tắt mặc định và chỉ chạy khi bạn chủ động bật trong *Cài đặt*.

## Tải về & Cài đặt

Tải bản cài đặt mới nhất tại trang **[GitHub Releases](https://github.com/khaihoang004/lantern/releases)**:

- **Windows**: Tải file cài đặt `.exe` để cài vào máy, hoặc tải bản portable `.zip` giải nén và chạy `Start-Lantern.bat`.
- **Ubuntu / Debian (Linux)**: Tải file `.deb` rồi cài đặt bằng lệnh:
  ```bash
  sudo apt install ./lantern-stream-*.deb
  ```
- **Android**: Tải và cài đặt trực tiếp file `.apk`.

## Cách sử dụng

### 1. Chia sẻ màn hình từ máy tính
1. Mở **Lantern Stream**, chọn chế độ (**Điều khiển từ xa** hoặc **Trình chiếu chỉ xem**).
2. Chọn nguồn phát (**Toàn màn hình** hoặc **Cửa sổ ứng dụng**).
3. Bấm **Bắt đầu chia sẻ** để nhận **Mã phòng P2P (9 số)**, **Mã PIN** và **Mã QR**.

### 2. Xem hoặc điều khiển từ máy tính khác
1. Mở **Lantern Stream**, nhập **Mã 9 số** và **Mã PIN** vào mục **Vào nhanh bằng Mã**.
2. Bấm **Kết nối ngay** để mở màn hình trực tiếp.

### 3. Xem hoặc điều khiển từ điện thoại Android
1. Mở ứng dụng **Lantern Stream** trên Android.
2. Bấm **Quét mã QR từ PC** và hướng camera vào mã QR trên màn hình máy tính (hoặc nhập tay Mã 9 số + PIN).
3. Trong lúc xem có thể bấm **Ngang / Dọc** để xoay toàn màn hình, bật **Điều khiển** để chạm/vuốt chuột và dùng bàn phím gửi phím sang máy tính.

### 4. Tạo & Tham gia Phòng họp
1. Chuyển sang tab **Phòng họp**, đặt tên phòng và chọn chế độ (*Họp chỉ xem*, *Trình chiếu* hoặc *Hỗ trợ điều khiển*). Có thể đặt thêm **PIN** hoặc bật **Phòng chờ duyệt** nếu cần.
2. Gửi **Mã phòng 9 số** hoặc **Mã QR** cho mọi người cùng tham gia.
