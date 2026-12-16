#include "flutter_window.h"

#include <flutter/standard_method_codec.h>
#include <objbase.h>
#include <shellapi.h>
#include <wincodec.h>
#include <wrl/client.h>

#include <algorithm>
#include <cstring>
#include <cwchar>
#include <cwctype>
#include <filesystem>
#include <fstream>
#include <optional>
#include <string>
#include <vector>

#include "flutter/generated_plugin_registrant.h"
#include "utils.h"

namespace {

using Microsoft::WRL::ComPtr;

constexpr size_t kMaxClipboardBytes = 256ULL * 1024ULL * 1024ULL;

struct ClipboardGuard {
  bool opened = false;
  explicit ClipboardGuard(HWND hwnd) {
    for (int attempt = 0; attempt < 3; ++attempt) {
      if (::OpenClipboard(hwnd) != FALSE) {
        opened = true;
        return;
      }
      ::Sleep(10);
    }
  }
  ~ClipboardGuard() {
    if (opened) ::CloseClipboard();
  }
};

std::wstring NewGuidString() {
  GUID guid{};
  if (FAILED(::CoCreateGuid(&guid))) {
    return std::to_wstring(::GetCurrentProcessId()) + L"-" +
           std::to_wstring(::GetTickCount64());
  }
  wchar_t buf[64]{};
  int n = ::StringFromGUID2(guid, buf, 64);
  if (n <= 2) {
    return std::to_wstring(::GetCurrentProcessId());
  }
  return std::wstring(buf + 1, static_cast<size_t>(n - 3));
}

bool IsClipboardOwnerAlive(const std::wstring& dir_name) {
  constexpr const wchar_t* kPrefix = L"unseen-clipboard-";
  const size_t prefix_len = std::wcslen(kPrefix);
  if (dir_name.rfind(kPrefix, 0) != 0) return false;
  const wchar_t* pid_start = dir_name.c_str() + prefix_len;
  wchar_t* end = nullptr;
  unsigned long parsed = std::wcstoul(pid_start, &end, 10);
  if (end == pid_start || *end != L'-' || parsed == 0) return false;
  DWORD pid = static_cast<DWORD>(parsed);
  if (pid == ::GetCurrentProcessId()) return true;
  HANDLE proc = ::OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
  if (!proc) {
    return ::GetLastError() == ERROR_ACCESS_DENIED;
  }
  DWORD exit_code = 0;
  bool alive = ::GetExitCodeProcess(proc, &exit_code) != FALSE &&
               exit_code == STILL_ACTIVE;
  ::CloseHandle(proc);
  return alive;
}

void CleanupStaleClipboardDirs(const std::wstring& keep_name) {
  std::error_code ec;
  auto base = std::filesystem::temp_directory_path(ec);
  if (ec) return;
  for (const auto& entry : std::filesystem::directory_iterator(base, ec)) {
    if (ec) break;
    auto name = entry.path().filename().wstring();
    if (name.rfind(L"unseen-clipboard-", 0) != 0 || name == keep_name) continue;
    if (IsClipboardOwnerAlive(name)) continue;
    std::error_code st_ec;
    if (entry.is_symlink(st_ec) || st_ec || !entry.is_directory(st_ec) || st_ec) {
      continue;
    }
    std::error_code rm_ec;
    std::filesystem::remove_all(entry.path(), rm_ec);
  }
}

std::wstring Utf8ToWide(const std::string& s) {
  if (s.empty()) return {};
  int len = ::MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()),
                                  nullptr, 0);
  if (len <= 0) return {};
  std::wstring out(static_cast<size_t>(len), L'\0');
  ::MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()),
                        out.data(), len);
  return out;
}

bool IsSupportedImagePath(const std::wstring& path) {
  std::error_code ec;
  if (!std::filesystem::is_regular_file(path, ec)) return false;
  std::wstring ext = std::filesystem::path(path).extension().wstring();
  if (!ext.empty() && ext[0] == L'.') ext.erase(0, 1);
  std::transform(ext.begin(), ext.end(), ext.begin(),
                 [](wchar_t c) { return static_cast<wchar_t>(std::towlower(c)); });
  return ext == L"png" || ext == L"jpg" || ext == L"jpeg" || ext == L"webp";
}

bool WriteBytes(const std::wstring& dst, const void* data, size_t size) {
  {
    std::ofstream out(std::filesystem::path(dst), std::ios::binary | std::ios::trunc);
    if (!out) return false;
    out.write(static_cast<const char*>(data), static_cast<std::streamsize>(size));
    out.close();
    if (out.good()) return true;
  }
  std::error_code ec;
  std::filesystem::remove(std::filesystem::path(dst), ec);
  return false;
}

// Converts a Win32 CF_DIB / CF_DIBV5 payload into a PNG file using WIC.
bool SaveDibAsPng(const uint8_t* dib, size_t dib_size, const std::wstring& dst) {
  if (dib_size < sizeof(BITMAPINFOHEADER)) return false;
  BITMAPINFOHEADER hdr{};
  std::memcpy(&hdr, dib, sizeof(BITMAPINFOHEADER));
  if (hdr.biSize < sizeof(BITMAPINFOHEADER) || hdr.biSize > dib_size ||
      hdr.biBitCount == 0) {
    return false;
  }

  uint64_t extra_bytes = 0;
  if (hdr.biCompression == BI_BITFIELDS && hdr.biSize == sizeof(BITMAPINFOHEADER)) {
    extra_bytes += 3ULL * sizeof(DWORD);
  }
  if (hdr.biBitCount <= 8) {
    uint64_t max_entries = 1ULL << hdr.biBitCount;
    uint64_t used = hdr.biClrUsed != 0 ? hdr.biClrUsed : max_entries;
    if (used > max_entries) return false;
    extra_bytes += used * sizeof(RGBQUAD);
  } else if (hdr.biClrUsed != 0) {
    if (hdr.biClrUsed > 256) return false;
    extra_bytes += static_cast<uint64_t>(hdr.biClrUsed) * sizeof(RGBQUAD);
  }

  uint64_t off_bits = sizeof(BITMAPFILEHEADER) + static_cast<uint64_t>(hdr.biSize) + extra_bytes;
  uint64_t total_size = sizeof(BITMAPFILEHEADER) + static_cast<uint64_t>(dib_size);
  if (total_size > kMaxClipboardBytes + sizeof(BITMAPFILEHEADER) ||
      off_bits > total_size ||
      total_size > UINT32_MAX) {
    return false;
  }

  HGLOBAL mem = ::GlobalAlloc(GMEM_MOVEABLE, static_cast<SIZE_T>(total_size));
  if (!mem) return false;
  void* ptr = ::GlobalLock(mem);
  if (!ptr) {
    ::GlobalFree(mem);
    return false;
  }
  BITMAPFILEHEADER bfh{};
  bfh.bfType = 0x4D42;  // 'BM'
  bfh.bfSize = static_cast<DWORD>(total_size);
  bfh.bfOffBits = static_cast<DWORD>(off_bits);
  std::memcpy(ptr, &bfh, sizeof(BITMAPFILEHEADER));
  std::memcpy(static_cast<uint8_t*>(ptr) + sizeof(BITMAPFILEHEADER), dib, dib_size);
  ::GlobalUnlock(mem);

  ComPtr<IStream> in_stream;
  if (FAILED(::CreateStreamOnHGlobal(mem, TRUE, &in_stream))) {
    ::GlobalFree(mem);
    return false;
  }

  bool ok = false;
  {
    ComPtr<IWICImagingFactory> factory;
    ComPtr<IWICBitmapDecoder> decoder;
    ComPtr<IWICBitmapFrameDecode> frame;
    ComPtr<IWICStream> out_stream;
    ComPtr<IWICBitmapEncoder> encoder;
    ComPtr<IWICBitmapFrameEncode> enc_frame;
    ok = SUCCEEDED(::CoCreateInstance(CLSID_WICImagingFactory, nullptr,
                                      CLSCTX_INPROC_SERVER,
                                      IID_PPV_ARGS(&factory))) &&
         SUCCEEDED(factory->CreateDecoderFromStream(
             in_stream.Get(), nullptr, WICDecodeMetadataCacheOnDemand,
             &decoder)) &&
         SUCCEEDED(decoder->GetFrame(0, &frame)) &&
         SUCCEEDED(factory->CreateStream(&out_stream)) &&
         SUCCEEDED(out_stream->InitializeFromFilename(dst.c_str(), GENERIC_WRITE)) &&
         SUCCEEDED(factory->CreateEncoder(GUID_ContainerFormatPng, nullptr,
                                          &encoder)) &&
         SUCCEEDED(encoder->Initialize(out_stream.Get(), WICBitmapEncoderNoCache)) &&
         SUCCEEDED(encoder->CreateNewFrame(&enc_frame, nullptr)) &&
         SUCCEEDED(enc_frame->Initialize(nullptr)) &&
         SUCCEEDED(enc_frame->WriteSource(frame.Get(), nullptr)) &&
         SUCCEEDED(enc_frame->Commit()) &&
         SUCCEEDED(encoder->Commit());
  }
  if (!ok) {
    std::error_code ec;
    std::filesystem::remove(std::filesystem::path(dst), ec);
  }
  return ok;
}

// Encodes an image file via WIC to an in-memory container (PNG or BMP).
bool EncodeImageToMemory(const std::wstring& path, const GUID& container,
                         std::vector<uint8_t>& out) {
  ComPtr<IWICImagingFactory> factory;
  if (FAILED(::CoCreateInstance(CLSID_WICImagingFactory, nullptr,
                                CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&factory)))) {
    return false;
  }
  ComPtr<IWICBitmapDecoder> decoder;
  if (FAILED(factory->CreateDecoderFromFilename(
          path.c_str(), nullptr, GENERIC_READ, WICDecodeMetadataCacheOnDemand,
          &decoder))) {
    return false;
  }
  ComPtr<IWICBitmapFrameDecode> frame;
  if (FAILED(decoder->GetFrame(0, &frame))) return false;

  ComPtr<IStream> mem_stream;
  if (FAILED(::CreateStreamOnHGlobal(nullptr, TRUE, &mem_stream))) return false;
  ComPtr<IWICBitmapEncoder> encoder;
  if (FAILED(factory->CreateEncoder(container, nullptr, &encoder)) ||
      FAILED(encoder->Initialize(mem_stream.Get(), WICBitmapEncoderNoCache))) {
    return false;
  }
  ComPtr<IWICBitmapFrameEncode> enc_frame;
  if (FAILED(encoder->CreateNewFrame(&enc_frame, nullptr)) ||
      FAILED(enc_frame->Initialize(nullptr)) ||
      FAILED(enc_frame->WriteSource(frame.Get(), nullptr)) ||
      FAILED(enc_frame->Commit()) ||
      FAILED(encoder->Commit())) {
    return false;
  }
  STATSTG stat{};
  if (FAILED(mem_stream->Stat(&stat, STATFLAG_NONAME))) return false;
  size_t len = static_cast<size_t>(stat.cbSize.QuadPart);
  if (len == 0 || len > kMaxClipboardBytes) return false;
  HGLOBAL hmem = nullptr;
  if (FAILED(::GetHGlobalFromStream(mem_stream.Get(), &hmem)) || !hmem) {
    return false;
  }
  void* ptr = ::GlobalLock(hmem);
  if (!ptr) return false;
  out.assign(static_cast<const uint8_t*>(ptr),
             static_cast<const uint8_t*>(ptr) + len);
  ::GlobalUnlock(hmem);
  return true;
}

bool SetClipboardGlobal(UINT format, const void* data, size_t size) {
  HGLOBAL hmem = ::GlobalAlloc(GMEM_MOVEABLE, size);
  if (!hmem) return false;
  void* ptr = ::GlobalLock(hmem);
  if (!ptr) {
    ::GlobalFree(hmem);
    return false;
  }
  std::memcpy(ptr, data, size);
  ::GlobalUnlock(hmem);
  if (!::SetClipboardData(format, hmem)) {
    ::GlobalFree(hmem);
    return false;
  }
  return true;
}

}  // namespace

FlutterWindow::FlutterWindow(const flutter::DartProject& project)
    : project_(project) {}

FlutterWindow::~FlutterWindow() {}

bool FlutterWindow::OnCreate() {
  if (!Win32Window::OnCreate()) {
    return false;
  }

  RECT frame = GetClientArea();

  // The size here must match the window dimensions to avoid unnecessary surface
  // creation / destruction in the startup path.
  flutter_controller_ = std::make_unique<flutter::FlutterViewController>(
      frame.right - frame.left, frame.bottom - frame.top, project_);
  // Ensure that basic setup of the controller was successful.
  if (!flutter_controller_->engine() || !flutter_controller_->view()) {
    return false;
  }
  RegisterPlugins(flutter_controller_->engine());
  SetupPlatformChannel();
  SetChildContent(flutter_controller_->view()->GetNativeWindow());

  flutter_controller_->engine()->SetNextFrameCallback([&]() {
    this->Show();
  });

  // Flutter can complete the first frame before the "show window" callback is
  // registered. The following call ensures a frame is pending to ensure the
  // window is shown. It is a no-op if the first frame hasn't completed yet.
  flutter_controller_->ForceRedraw();

  return true;
}

void FlutterWindow::SetupPlatformChannel() {
  platform_channel_ =
      std::make_unique<flutter::MethodChannel<flutter::EncodableValue>>(
          flutter_controller_->engine()->messenger(),
          "com.lollipopkit.unseen/platform",
          &flutter::StandardMethodCodec::GetInstance());

  platform_channel_->SetMethodCallHandler(
      [this](const flutter::MethodCall<flutter::EncodableValue>& call,
             std::unique_ptr<flutter::MethodResult<flutter::EncodableValue>>
                 result) {
        const auto& method = call.method_name();
        if (method == "readClipboardImage") {
          flutter::EncodableList paths;
          bool had_file_drop = false;
          std::vector<std::wstring> raw_drop_files;
          std::vector<uint8_t> raw_png;
          std::vector<uint8_t> raw_dib;

          // Copy raw clipboard payload quickly and release the OS clipboard lock
          // before performing any filesystem stat, disk I/O, or WIC encoding.
          {
            ClipboardGuard guard(GetHandle());
            if (!guard.opened) {
              result->Success(flutter::EncodableValue(paths));
              return;
            }

            if (::IsClipboardFormatAvailable(CF_HDROP)) {
              HDROP hdrop = static_cast<HDROP>(::GetClipboardData(CF_HDROP));
              if (hdrop) {
                UINT count = ::DragQueryFileW(hdrop, 0xFFFFFFFF, nullptr, 0);
                if (count > 0) {
                  had_file_drop = true;
                  raw_drop_files.reserve(count);
                  for (UINT i = 0; i < count; ++i) {
                    UINT len = ::DragQueryFileW(hdrop, i, nullptr, 0);
                    if (len == 0) continue;
                    std::wstring file(static_cast<size_t>(len) + 1, L'\0');
                    UINT copied = ::DragQueryFileW(hdrop, i, file.data(), len + 1);
                    if (copied == 0) continue;
                    file.resize(copied);
                    raw_drop_files.push_back(std::move(file));
                  }
                }
              }
            }

            if (!had_file_drop) {
              UINT png_fmt = ::RegisterClipboardFormatW(L"PNG");
              if (png_fmt != 0 && ::IsClipboardFormatAvailable(png_fmt)) {
                HANDLE hdata = ::GetClipboardData(png_fmt);
                if (hdata) {
                  size_t sz = ::GlobalSize(hdata);
                  void* ptr = ::GlobalLock(hdata);
                  if (ptr && sz > 0 && sz <= kMaxClipboardBytes) {
                    const auto* bytes = static_cast<const uint8_t*>(ptr);
                    raw_png.assign(bytes, bytes + sz);
                  }
                  if (ptr) ::GlobalUnlock(hdata);
                }
              }
            }

            if (!had_file_drop && raw_png.empty()) {
              for (UINT fmt :
                   {static_cast<UINT>(CF_DIBV5), static_cast<UINT>(CF_DIB)}) {
                if (!::IsClipboardFormatAvailable(fmt)) continue;
                HANDLE hdata = ::GetClipboardData(fmt);
                if (!hdata) continue;
                size_t sz = ::GlobalSize(hdata);
                void* ptr = ::GlobalLock(hdata);
                if (ptr && sz > 0 && sz <= kMaxClipboardBytes) {
                  const auto* bytes = static_cast<const uint8_t*>(ptr);
                  raw_dib.assign(bytes, bytes + sz);
                }
                if (ptr) ::GlobalUnlock(hdata);
                if (!raw_dib.empty()) break;
              }
            }
          }

          // When files were copied (CF_HDROP), stat/filter them outside the
          // clipboard lock and never fall back to bitmap icons.
          if (had_file_drop) {
            for (const auto& file : raw_drop_files) {
              if (IsSupportedImagePath(file)) {
                std::string utf8 = Utf8FromUtf16(file.c_str());
                if (!utf8.empty()) {
                  paths.emplace_back(std::move(utf8));
                }
              }
            }
            result->Success(flutter::EncodableValue(paths));
            return;
          }

          if (raw_png.empty() && raw_dib.empty()) {
            result->Success(flutter::EncodableValue(paths));
            return;
          }

          if (clipboard_dir_.empty()) {
            std::error_code ec;
            auto base = std::filesystem::temp_directory_path(ec);
            if (!ec) {
              std::wstring dir_name = L"unseen-clipboard-" +
                                      std::to_wstring(::GetCurrentProcessId()) +
                                      L"-" + NewGuidString();
              CleanupStaleClipboardDirs(dir_name);
              auto dir = base / dir_name;
              std::filesystem::create_directories(dir, ec);
              if (!ec) clipboard_dir_ = dir.wstring();
            }
          }
          if (clipboard_dir_.empty()) {
            result->Success(flutter::EncodableValue(paths));
            return;
          }

          clipboard_seq_ += 1;
          std::wstring dst =
              (std::filesystem::path(clipboard_dir_) /
               (L"clipboard-" + std::to_wstring(clipboard_seq_) + L".png"))
                  .wstring();

          bool saved = !raw_png.empty()
                           ? WriteBytes(dst, raw_png.data(), raw_png.size())
                           : SaveDibAsPng(raw_dib.data(), raw_dib.size(), dst);
          if (saved) {
            std::string utf8 = Utf8FromUtf16(dst.c_str());
            if (!utf8.empty()) paths.emplace_back(std::move(utf8));
          }

          result->Success(flutter::EncodableValue(paths));
        } else if (method == "copyImage") {
          bool ok = false;
          if (const auto* args =
                  std::get_if<flutter::EncodableMap>(call.arguments())) {
            auto it = args->find(flutter::EncodableValue("path"));
            if (it != args->end()) {
              if (const auto* path_utf8 = std::get_if<std::string>(&it->second)) {
                std::wstring wpath = Utf8ToWide(*path_utf8);
                std::vector<uint8_t> png_bytes;
                std::vector<uint8_t> bmp_bytes;
                bool has_png = EncodeImageToMemory(wpath, GUID_ContainerFormatPng, png_bytes);
                bool has_bmp = EncodeImageToMemory(wpath, GUID_ContainerFormatBmp, bmp_bytes);
                if (has_png || has_bmp) {
                  ClipboardGuard guard(GetHandle());
                  if (guard.opened && ::EmptyClipboard()) {
                    UINT png_fmt = ::RegisterClipboardFormatW(L"PNG");
                    if (has_png && png_fmt != 0) {
                      ok = SetClipboardGlobal(png_fmt, png_bytes.data(), png_bytes.size()) || ok;
                    }
                    if (has_bmp && bmp_bytes.size() > sizeof(BITMAPFILEHEADER)) {
                      ok = SetClipboardGlobal(
                               CF_DIB, bmp_bytes.data() + sizeof(BITMAPFILEHEADER),
                               bmp_bytes.size() - sizeof(BITMAPFILEHEADER)) ||
                           ok;
                    }
                  }
                }
              }
            }
          }
          result->Success(flutter::EncodableValue(ok));
        } else if (method == "getIncomingFiles") {
          result->Success(flutter::EncodableValue(flutter::EncodableList{}));
        } else if (method == "prepareImage") {
          if (const auto* args =
                  std::get_if<flutter::EncodableMap>(call.arguments())) {
            auto it = args->find(flutter::EncodableValue("path"));
            if (it != args->end()) {
              result->Success(it->second);
              return;
            }
          }
          result->Success();
        } else {
          result->NotImplemented();
        }
      });
}

void FlutterWindow::OnDestroy() {
  platform_channel_.reset();
  if (!clipboard_dir_.empty()) {
    std::error_code ec;
    std::filesystem::remove_all(std::filesystem::path(clipboard_dir_), ec);
    clipboard_dir_.clear();
  }
  if (flutter_controller_) {
    flutter_controller_ = nullptr;
  }

  Win32Window::OnDestroy();
}

LRESULT
FlutterWindow::MessageHandler(HWND hwnd, UINT const message,
                              WPARAM const wparam,
                              LPARAM const lparam) noexcept {
  // Give Flutter, including plugins, an opportunity to handle window messages.
  if (flutter_controller_) {
    std::optional<LRESULT> result =
        flutter_controller_->HandleTopLevelWindowProc(hwnd, message, wparam,
                                                      lparam);
    if (result) {
      return *result;
    }
  }

  switch (message) {
    case WM_FONTCHANGE:
      flutter_controller_->engine()->ReloadSystemFonts();
      break;
  }

  return Win32Window::MessageHandler(hwnd, message, wparam, lparam);
}
