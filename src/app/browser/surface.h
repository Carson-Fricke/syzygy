#pragma once
#include <d3d11_1.h>
#include <dxgi1_2.h>
#include <wrl/client.h>
#include <algorithm>

// CEF owns an accelerated frame until its callback returns. Copy on the GPU
// to a flip chain we own. During live resize DXGI stretches the previous
// frame until Chromium produces a frame at the new size.
class Surface {
  template <class T>
  using Ptr = Microsoft::WRL::ComPtr<T>;
  Ptr<ID3D11Device1> device;
  Ptr<ID3D11DeviceContext> context;
  Ptr<IDXGISwapChain1> chain;
  Ptr<ID3D11Texture2D> frame, popup;
  UINT width = 0, height = 0;
  int x = 0, y = 0;
  HWND window = nullptr;

  bool Allocate(Ptr<ID3D11Texture2D>& tex, UINT w, UINT h) {
    D3D11_TEXTURE2D_DESC desc{};
    if (tex) {
      tex->GetDesc(&desc);
      if (desc.Width == w && desc.Height == h)
        return true;
      tex.Reset();
    }
    desc.Width = w;
    desc.Height = h;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.ArraySize = desc.MipLevels = desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    return SUCCEEDED(device->CreateTexture2D(&desc, nullptr, &tex));
  }

 public:
  bool Init(HWND hwnd) {
    window = hwnd;
    Ptr<ID3D11Device> base;
    auto create = [&](D3D_DRIVER_TYPE driver) {
      return D3D11CreateDevice(nullptr, driver, nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr,
                               0, D3D11_SDK_VERSION, &base, nullptr, &context);
    };
    return (SUCCEEDED(create(D3D_DRIVER_TYPE_HARDWARE)) ||
            SUCCEEDED(create(D3D_DRIVER_TYPE_WARP))) &&
           SUCCEEDED(base.As(&device));
  }

  bool Update(bool is_popup, HANDLE handle, const void* pixels, UINT w, UINT h) {
    if (!device)
      return false;
    auto& dst = is_popup ? popup : frame;
    Ptr<ID3D11Texture2D> src;
    if (handle) {
      if (FAILED(device->OpenSharedResource1(handle, IID_PPV_ARGS(&src))))
        return false;
      D3D11_TEXTURE2D_DESC desc{};
      src->GetDesc(&desc);
      w = desc.Width;
      h = desc.Height;
    }
    if (!w || !h || !Allocate(dst, w, h))
      return false;
    if (src)
      context->CopyResource(dst.Get(), src.Get());
    else
      context->UpdateSubresource(dst.Get(), 0, nullptr, pixels, w * 4, 0);
    if (!is_popup) {
      if (!chain) {
        Ptr<IDXGIDevice> dx;
        Ptr<IDXGIAdapter> adapter;
        Ptr<IDXGIFactory2> factory;
        if (FAILED(device.As(&dx)) || FAILED(dx->GetAdapter(&adapter)) ||
            FAILED(adapter->GetParent(IID_PPV_ARGS(&factory))))
          return false;
        DXGI_SWAP_CHAIN_DESC1 d{};
        d.Width = w;
        d.Height = h;
        d.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        d.SampleDesc.Count = 1;
        d.BufferCount = 2;
        d.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
        d.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
        d.Scaling = DXGI_SCALING_STRETCH;
        if (FAILED(factory->CreateSwapChainForHwnd(device.Get(), window, &d, nullptr, nullptr,
                                                   &chain)))
          return false;
        factory->MakeWindowAssociation(window, DXGI_MWA_NO_ALT_ENTER);
      } else if ((width != w || height != h) &&
                 FAILED(chain->ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, 0)))
        return false;
      width = w;
      height = h;
    }
    Present();
    return true;
  }
  void Popup(int left, int top) {
    x = left;
    y = top;
  }
  void ClearPopup() {
    popup.Reset();
    Present();
  }
  void Present() {
    Ptr<ID3D11Texture2D> back;
    if (!chain || !frame || FAILED(chain->GetBuffer(0, IID_PPV_ARGS(&back))))
      return;
    context->CopyResource(back.Get(), frame.Get());
    if (popup && x >= 0 && y >= 0 && UINT(x) < width && UINT(y) < height) {
      D3D11_TEXTURE2D_DESC desc{};
      popup->GetDesc(&desc);
      D3D11_BOX box{0, 0, 0, (std::min)(width - x, desc.Width), (std::min)(height - y, desc.Height),
                    1};
      context->CopySubresourceRegion(back.Get(), 0, x, y, 0, popup.Get(), 0, &box);
    }
    chain->Present(0, 0);
  }
};
