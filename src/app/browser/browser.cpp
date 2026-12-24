// One sandboxed, local-only CEF host. The only control channel is the pair
// of inherited pipes. Web content receives no bindings or debugging port.
#include "include/cef_app.h"
#include "include/cef_sandbox_win.h"
#include "include/cef_parser.h"
#include "include/cef_task.h"
#include "include/cef_devtools_message_observer.h"
#include "surface.h"
#include <windowsx.h>
#include <cmath>
#include <iostream>
#include <map>
#include <thread>
#include <deque>

namespace {
using Dict = CefRefPtr<CefDictionaryValue>;
using Browser = CefRefPtr<CefBrowser>;
class Tab;
std::map<int, CefRefPtr<Tab>> tabs;
bool quitting = false;
bool gpu = true;
constexpr wchar_t kClass[] = L"SyzygyBrowserSurface";

void Send(int id, const std::string& event, const std::string& data = "", int request = 0) {
  auto message = CefDictionaryValue::Create();
  message->SetInt("id", id);
  message->SetString("event", event);
  message->SetString("data", data);
  if (request)
    message->SetInt("request", request);
  auto value = CefValue::Create();
  value->SetDictionary(message);
  std::cout << CefWriteJSON(value, JSON_WRITER_DEFAULT).ToString() << std::endl;
}

bool allowed(const std::string& url) {
  return url == "about:blank" || url.starts_with("https://") || url.starts_with("http://");
}

class Tab final : public CefClient,
                  public CefRenderHandler,
                  public CefDisplayHandler,
                  public CefLifeSpanHandler,
                  public CefRequestHandler,
                  public CefLoadHandler,
                  public CefDevToolsMessageObserver {
  IMPLEMENT_REFCOUNTING(Tab);
  int id;
  HWND hwnd = nullptr;
  Surface surface;
  Browser browser;
  CefRefPtr<CefRegistration> observer;
  std::map<int, int> requests;
  std::deque<std::string> console, network;
  std::string url;
  CefRect bounds{0, 0, 1024, 720};
  float scale = 1;
  bool visible = false, closing = false, ready = false, tracking = false;
  HCURSOR cursor = LoadCursor(nullptr, IDC_ARROW);

 public:
  explicit Tab(int i) : id(i) {}
  CefRefPtr<CefRenderHandler> GetRenderHandler() override { return this; }
  CefRefPtr<CefLifeSpanHandler> GetLifeSpanHandler() override { return this; }
  CefRefPtr<CefDisplayHandler> GetDisplayHandler() override { return this; }
  CefRefPtr<CefRequestHandler> GetRequestHandler() override { return this; }
  CefRefPtr<CefLoadHandler> GetLoadHandler() override { return this; }

  bool Open(Dict args) {
    auto parent =
        reinterpret_cast<HWND>(_strtoui64(args->GetString("host").ToString().c_str(), nullptr, 10));
    url = args->GetString("url");
    if (!IsWindow(parent) || !allowed(url))
      return false;
    hwnd = CreateWindowExW(WS_EX_NOPARENTNOTIFY, kClass, L"", WS_CHILD | WS_CLIPSIBLINGS, 0, 0, 1,
                           1, parent, nullptr, GetModuleHandle(nullptr), this);
    if (!hwnd || !surface.Init(hwnd))
      return false;
    CefWindowInfo info;
    info.SetAsWindowless(hwnd);
    info.shared_texture_enabled = gpu;
    CefBrowserSettings settings;
    settings.windowless_frame_rate = 120;
    settings.background_color = CefColorSetARGB(255, 31, 32, 35);
    // Private, in-memory storage per tab. No import from a user's browser.
    auto ctx = CefRequestContext::CreateContext(CefRequestContextSettings(), nullptr);
    return CefBrowserHost::CreateBrowser(info, this, url, settings, nullptr, ctx);
  }
  ~Tab() override {
    if (hwnd)
      DestroyWindow(hwnd);
  }
  void OnAfterCreated(Browser b) override {
    browser = b;
    if (closing) {
      Close();
      return;
    }
    observer = b->GetHost()->AddDevToolsMessageObserver(this);
    b->GetHost()->ExecuteDevToolsMethod(0, "Network.enable", nullptr);
    b->GetHost()->WasHidden(!visible);
    b->GetHost()->WasResized();
    Send(id, "created");
  }
  void Close() {
    closing = true;
    ShowWindow(hwnd, SW_HIDE);
    if (browser)
      browser->GetHost()->CloseBrowser(true);
  }
  void OnBeforeClose(Browser) override {
    observer = nullptr;
    browser = nullptr;
    if (hwnd) {
      DestroyWindow(hwnd);
      hwnd = nullptr;
    }
    tabs.erase(id);
    Send(id, "closed");
    if (quitting && tabs.empty())
      CefQuitMessageLoop();
  }
  bool OnBeforePopup(Browser,
                     CefRefPtr<CefFrame>,
                     int,
                     const CefString& target,
                     const CefString&,
                     CefLifeSpanHandler::WindowOpenDisposition,
                     bool gesture,
                     const CefPopupFeatures&,
                     CefWindowInfo&,
                     CefRefPtr<CefClient>&,
                     CefBrowserSettings&,
                     Dict&,
                     bool*) override {
    if (gesture && allowed(target.ToString()))
      Send(id, "popup", target.ToString());
    return true;
  }
  bool OnBeforeBrowse(Browser,
                      CefRefPtr<CefFrame> frame,
                      CefRefPtr<CefRequest> req,
                      bool,
                      bool) override {
    return frame->IsMain() && !allowed(req->GetURL().ToString());
  }
  void OnAddressChange(Browser, CefRefPtr<CefFrame> frame, const CefString& address) override {
    if (frame->IsMain()) {
      url = address;
      Send(id, "url", url);
    }
  }
  void OnTitleChange(Browser, const CefString& title) override {
    Send(id, "title", title.ToString().substr(0, 512));
  }
  void OnLoadingStateChange(Browser, bool loading, bool, bool) override {
    Send(id, loading ? "loading" : "loaded", url);
  }
  void OnLoadError(Browser,
                   CefRefPtr<CefFrame> frame,
                   ErrorCode code,
                   const CefString& text,
                   const CefString&) override {
    if (frame->IsMain() && code != ERR_ABORTED)
      Send(id, "error", text.ToString());
  }
  bool OnConsoleMessage(Browser,
                        cef_log_severity_t,
                        const CefString& text,
                        const CefString&,
                        int) override {
    if (console.size() == 64)
      console.pop_front();
    console.push_back(text.ToString().substr(0, 512));
    return true;
  }
  void OnDevToolsEvent(Browser, const CefString& method, const void* data, size_t size) override {
    if (method != "Network.responseReceived")
      return;
    auto v = CefParseJSON(data, size, JSON_PARSER_RFC);
    if (!v || v->GetType() != VTYPE_DICTIONARY)
      return;
    auto response = v->GetDictionary()->GetDictionary("response");
    if (!response)
      return;
    if (network.size() == 64)
      network.pop_front();
    auto path = response->GetString("url").ToString();
    network.push_back(std::to_string(response->GetInt("status")) + " " +
                      path.substr(0, (std::min)(size_t(512), path.find_first_of("?#"))));
  }
  void OnDevToolsMethodResult(Browser,
                              int message_id,
                              bool success,
                              const void* data,
                              size_t size) override {
    auto it = requests.find(message_id);
    if (it == requests.end())
      return;
    if (size > 32 * 1024 * 1024) {
      Send(id, "error", "Browser response too large", it->second);
    } else {
      Send(id, success ? "result" : "error", std::string(static_cast<const char*>(data), size),
           it->second);
    }
    requests.erase(it);
  }
  void Command(Dict args) {
    const std::string op = args->GetString("op");
    const int request = args->GetInt("request");
    if (op == "close") {
      if (!closing)
        Close();
      return;
    }
    if (closing)
      return;
    if (op == "bounds") {
      bool show = args->GetBool("visible");
      if (show) {
        const CefRect next(args->GetInt("x"), args->GetInt("y"), args->GetInt("w"),
                           args->GetInt("h"));
        const float dpi = static_cast<float>(
            args->GetType("scale") == VTYPE_INT ? args->GetInt("scale") : args->GetDouble("scale"));
        if (dpi <= 0 || next.width < 1 || next.height < 1)
          return;
        const bool dpi_changed = dpi != scale;
        bool changed = next.width != bounds.width || next.height != bounds.height || dpi_changed;
        scale = dpi;
        bounds = next;
        SetWindowPos(hwnd, HWND_TOP, next.x, next.y, next.width, next.height,
                     SWP_NOACTIVATE | SWP_SHOWWINDOW);
        if (browser && changed) {
          if (dpi_changed)
            browser->GetHost()->NotifyScreenInfoChanged();
          browser->GetHost()->WasResized();
        }
      } else
        ShowWindow(hwnd, SW_HIDE);
      if (browser && visible != show)
        browser->GetHost()->WasHidden(!show);
      visible = show;
      return;
    }
    if (!browser) {
      Send(id, "error", "Browser is starting. Retry shortly.", request);
      return;
    }
    if (op == "navigate" && allowed(args->GetString("url").ToString()))
      browser->GetMainFrame()->LoadURL(args->GetString("url"));
    else if (op == "back")
      browser->GoBack();
    else if (op == "forward")
      browser->GoForward();
    else if (op == "stop")
      browser->StopLoad();
    else if (op == "reload")
      browser->Reload();
    else if (op == "focus")
      SetFocus(hwnd);
    else if (op == "console" || op == "network") {
      std::string log;
      for (const auto& entry : op == "console" ? console : network)
        log += entry + "\n";
      Send(id, "result", log, request);
      return;
    } else if (op == "cdp") {
      auto method = args->GetString("method");
      if (method != "Runtime.evaluate" && method != "Page.captureScreenshot") {
        Send(id, "error", "Unsupported method", request);
        return;
      }
      int msg = browser->GetHost()->ExecuteDevToolsMethod(0, method, args->GetDictionary("params"));
      if (msg)
        requests[msg] = request;
      else
        Send(id, "error", "DevTools unavailable", request);
      return;
    } else {
      Send(id, "error", "Unsupported action or address", request);
      return;
    }
    if (request)
      Send(id, "result", "OK", request);
  }
  int dip(int value) const { return static_cast<int>(std::round(value / scale)); }
  void GetViewRect(Browser, CefRect& rect) override {
    rect = {0, 0, (std::max)(1, dip(bounds.width)), (std::max)(1, dip(bounds.height))};
  }
  bool GetScreenInfo(Browser, CefScreenInfo& info) override {
    info.device_scale_factor = scale;
    info.rect = info.available_rect = {0, 0, (std::max)(1, dip(bounds.width)),
                                       (std::max)(1, dip(bounds.height))};
    return true;
  }
  bool GetScreenPoint(Browser, int x, int y, int& sx, int& sy) override {
    POINT p{LONG(x * scale), LONG(y * scale)};
    ClientToScreen(hwnd, &p);
    sx = p.x;
    sy = p.y;
    return true;
  }
  bool OnCursorChange(Browser,
                      CefCursorHandle c,
                      cef_cursor_type_t,
                      const CefCursorInfo&) override {
    cursor = c;
    if (tracking)
      SetCursor(c);
    return true;
  }
  void OnPopupSize(Browser, const CefRect& rect) override {
    surface.Popup(int(rect.x * scale), int(rect.y * scale));
  }
  void OnPopupShow(Browser, bool show) override {
    if (!show)
      surface.ClearPopup();
  }
  void Paint(bool popup, HANDLE handle, const void* pixels, UINT width, UINT height) {
    if (!surface.Update(popup, handle, pixels, width, height)) {
      if (!ready)
        Send(id, "error", "GPU surface unavailable");
      ready = true;
    } else if (!ready) {
      Send(id, "paint", handle ? "shared texture" : "software");
      ready = true;
    }
  }
  void OnAcceleratedPaint(Browser,
                          PaintElementType type,
                          const RectList&,
                          const CefAcceleratedPaintInfo& info) override {
    Paint(type == PET_POPUP, info.shared_texture_handle, nullptr, 0, 0);
  }
  void OnPaint(Browser, PaintElementType type, const RectList&, const void* pixels, int w, int h)
      override {
    Paint(type == PET_POPUP, nullptr, pixels, w, h);
  }
  static LRESULT CALLBACK Proc(HWND wnd, UINT msg, WPARAM w, LPARAM l) {
    if (msg == WM_NCCREATE) {
      SetWindowLongPtrW(
          wnd, GWLP_USERDATA,
          reinterpret_cast<LONG_PTR>(reinterpret_cast<CREATESTRUCTW*>(l)->lpCreateParams));
    }
    auto* tab = reinterpret_cast<Tab*>(GetWindowLongPtrW(wnd, GWLP_USERDATA));
    if (!tab || !tab->browser)
      return DefWindowProcW(wnd, msg, w, l);
    auto host = tab->browser->GetHost();
    auto down = [](int key) { return (GetKeyState(key) & 0x8000) != 0; };
    int mods = (down(VK_SHIFT) ? EVENTFLAG_SHIFT_DOWN : 0) |
               (down(VK_CONTROL) ? EVENTFLAG_CONTROL_DOWN : 0) |
               (down(VK_MENU) ? EVENTFLAG_ALT_DOWN : 0) |
               (down(VK_LBUTTON) ? EVENTFLAG_LEFT_MOUSE_BUTTON : 0) |
               (down(VK_RBUTTON) ? EVENTFLAG_RIGHT_MOUSE_BUTTON : 0) |
               (down(VK_MBUTTON) ? EVENTFLAG_MIDDLE_MOUSE_BUTTON : 0);
    POINT p{GET_X_LPARAM(l), GET_Y_LPARAM(l)};
    if (msg == WM_MOUSEWHEEL || msg == WM_MOUSEHWHEEL)
      ScreenToClient(wnd, &p);
    CefMouseEvent mouse;
    mouse.x = tab->dip(p.x);
    mouse.y = tab->dip(p.y);
    mouse.modifiers = mods;
    switch (msg) {
      case WM_ERASEBKGND:
        return 1;
      case WM_SETCURSOR:
        SetCursor(tab->cursor);
        return TRUE;
      case WM_SETFOCUS:
        host->SetFocus(true);
        Send(tab->id, "focus");
        return 0;
      case WM_KILLFOCUS:
        host->SetFocus(false);
        return 0;
      case WM_MOUSEMOVE:
        if (!tab->tracking) {
          TRACKMOUSEEVENT t{sizeof(t), TME_LEAVE, wnd, 0};
          TrackMouseEvent(&t);
          tab->tracking = true;
        }
        host->SendMouseMoveEvent(mouse, false);
        return 0;
      case WM_MOUSELEAVE:
        tab->tracking = false;
        host->SendMouseMoveEvent(mouse, true);
        return 0;
      case WM_MOUSEWHEEL:
      case WM_MOUSEHWHEEL: {
        int d = GET_WHEEL_DELTA_WPARAM(w);
        bool horizontal = msg == WM_MOUSEHWHEEL || down(VK_SHIFT);
        host->SendMouseWheelEvent(mouse, horizontal ? d : 0, horizontal ? 0 : d);
        return 0;
      }
      case WM_LBUTTONDOWN:
      case WM_LBUTTONUP:
      case WM_LBUTTONDBLCLK:
      case WM_RBUTTONDOWN:
      case WM_RBUTTONUP:
      case WM_RBUTTONDBLCLK: {
        bool up = msg == WM_LBUTTONUP || msg == WM_RBUTTONUP;
        if (up)
          ReleaseCapture();
        else {
          SetCapture(wnd);
          SetFocus(wnd);
        }
        const bool twice = msg == WM_LBUTTONDBLCLK || msg == WM_RBUTTONDBLCLK;
        host->SendMouseClickEvent(mouse, msg >= WM_RBUTTONDOWN ? MBT_RIGHT : MBT_LEFT, up,
                                  twice ? 2 : 1);
        return 0;
      }
      case WM_SYSKEYDOWN:
      case WM_SYSKEYUP:
      case WM_KEYDOWN:
      case WM_KEYUP:
      case WM_CHAR:
      case WM_SYSCHAR: {
        if (msg == WM_KEYDOWN && down(VK_CONTROL) &&
            (w == 'L' || w == 'W' || w == 'R' || w == 'T')) {
          Send(tab->id, "shortcut", std::string(1, static_cast<char>(w)));
          return 0;
        }
        CefKeyEvent event;
        event.windows_key_code = static_cast<int>(w);
        event.native_key_code = static_cast<int>(l);
        event.is_system_key = msg == WM_SYSKEYDOWN || msg == WM_SYSKEYUP || msg == WM_SYSCHAR;
        event.modifiers = mods;
        event.type = (msg == WM_CHAR || msg == WM_SYSCHAR)     ? KEYEVENT_CHAR
                     : (msg == WM_KEYUP || msg == WM_SYSKEYUP) ? KEYEVENT_KEYUP
                                                               : KEYEVENT_RAWKEYDOWN;
        host->SendKeyEvent(event);
        return 0;
      }
    }
    return DefWindowProcW(wnd, msg, w, l);
  }
};

class CommandTask final : public CefTask {
  IMPLEMENT_REFCOUNTING(CommandTask);
  std::string line;

 public:
  explicit CommandTask(std::string s) : line(std::move(s)) {}
  void Execute() override {
    if (line.empty()) {
      quitting = true;
      if (tabs.empty())
        CefQuitMessageLoop();
      auto remaining = tabs;
      for (const auto& tab : remaining)
        tab.second->Close();
      return;
    }
    auto value = CefParseJSON(line, JSON_PARSER_RFC);
    if (!value || value->GetType() != VTYPE_DICTIONARY)
      return;
    auto args = value->GetDictionary();
    int id = args->GetInt("id");
    auto it = tabs.find(id);
    if (args->GetString("op") == "open" && it == tabs.end()) {
      CefRefPtr<Tab> tab = new Tab(id);
      if (tab->Open(args))
        tabs.emplace(id, tab);
      else
        Send(id, "error", "Could not initialize the browser surface");
    } else if (it != tabs.end())
      it->second->Command(args);
    else if (args->GetInt("request"))
      Send(id, "error", "Unknown browser tab", args->GetInt("request"));
  }
};
}  // namespace

int RunConsoleMain(int, char*[], void* sandbox, cef_version_info_t*) {
  CefMainArgs args(GetModuleHandle(nullptr));
  int result = CefExecuteProcess(args, nullptr, sandbox);
  if (result >= 0)
    return result;
  if (!sandbox)
    return 2;
  CefSettings settings;
  settings.windowless_rendering_enabled = true;
  settings.log_severity = LOGSEVERITY_ERROR;
  settings.command_line_args_disabled = true;
  if (!CefInitialize(args, settings, nullptr, sandbox))
    return 3;
  WNDCLASSW wc{};
  wc.style = CS_DBLCLKS;
  wc.hInstance = GetModuleHandle(nullptr);
  wc.lpfnWndProc = Tab::Proc;
  wc.lpszClassName = kClass;
  RegisterClassW(&wc);
  gpu = GetEnvironmentVariableW(L"SYZYGY_CEF_SOFTWARE", nullptr, 0) == 0;
  Send(0, "ready");
  std::thread input([] {
    std::string line;
    while (std::getline(std::cin, line)) {
      if (!line.empty())
        CefPostTask(TID_UI, new CommandTask(std::move(line)));
    }
    CefPostTask(TID_UI, new CommandTask(""));
  });
  CefRunMessageLoop();
  input.join();
  CefShutdown();
  return 0;
}
