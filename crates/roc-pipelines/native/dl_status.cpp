// DeckLink SDK helpers used alongside GStreamer's decklink elements:
// - read-only status queries (IDeckLinkStatus): the format actually arriving on
//   an input while our capture pipeline holds it locked to another mode;
// - ST 2110 sender activation (IDeckLinkIPFlow::Enable) for DeckLink IP cards,
//   which otherwise may not start transmitting after a host reboot.
// Never enables video input/output itself; safe alongside decklinkvideosrc/sink.

#include <cstdint>
#include <mutex>
#include <vector>

#include "DeckLinkAPI.h"

namespace {

std::mutex g_mu;
bool g_init = false;
// Index = DeckLink iterator order = GStreamer `device-number`.
std::vector<IDeckLinkStatus*> g_status;
// Same index; nullptr on non-IP devices.
std::vector<IDeckLinkIPExtensions*> g_ipx;

void init_locked() {
    if (g_init) {
        return;
    }
    g_init = true;
    IDeckLinkIterator* it = CreateDeckLinkIteratorInstance();
    if (it == nullptr) {
        return;
    }
    IDeckLink* dl = nullptr;
    while (it->Next(&dl) == S_OK) {
        IDeckLinkStatus* st = nullptr;
        if (dl->QueryInterface(IID_IDeckLinkStatus, reinterpret_cast<void**>(&st)) != S_OK) {
            st = nullptr;
        }
        g_status.push_back(st);
        IDeckLinkIPExtensions* ipx = nullptr;
        if (dl->QueryInterface(IID_IDeckLinkIPExtensions, reinterpret_cast<void**>(&ipx)) != S_OK) {
            ipx = nullptr;
        }
        g_ipx.push_back(ipx);
        dl->Release();
    }
    it->Release();
}

}  // namespace

extern "C" {

struct roc_dl_status {
    int32_t available;
    int32_t locked;
    uint32_t detected_mode;  // BMDDisplayMode four-cc, 0 when not reported
    uint32_t current_mode;   // BMDDisplayMode four-cc, 0 when not reported
};

int32_t roc_dl_device_count() {
    std::lock_guard<std::mutex> guard(g_mu);
    init_locked();
    return static_cast<int32_t>(g_status.size());
}

// 0 on success, -1 when the index has no status interface.
int32_t roc_dl_query(uint32_t index, roc_dl_status* out) {
    if (out == nullptr) {
        return -1;
    }
    *out = roc_dl_status{};
    std::lock_guard<std::mutex> guard(g_mu);
    init_locked();
    if (index >= g_status.size() || g_status[index] == nullptr) {
        return -1;
    }
    IDeckLinkStatus* st = g_status[index];
    bool locked = false;
    if (st->GetFlag(bmdDeckLinkStatusVideoInputSignalLocked, &locked) == S_OK) {
        out->locked = locked ? 1 : 0;
    }
    int64_t v = 0;
    if (st->GetInt(bmdDeckLinkStatusDetectedVideoInputMode, &v) == S_OK) {
        out->detected_mode = static_cast<uint32_t>(v);
    }
    v = 0;
    if (st->GetInt(bmdDeckLinkStatusCurrentVideoInputMode, &v) == S_OK) {
        out->current_mode = static_cast<uint32_t>(v);
    }
    out->available = 1;
    return 0;
}

// Enable every sender (output) IP flow on device `index`.
// Returns the number of flows enabled; -1 when the device has no IP flows API.
// `*failed` (optional) receives the number of flows whose Enable() failed.
int32_t roc_dl_enable_output_flows(uint32_t index, int32_t* failed) {
    if (failed != nullptr) {
        *failed = 0;
    }
    std::lock_guard<std::mutex> guard(g_mu);
    init_locked();
    if (index >= g_ipx.size() || g_ipx[index] == nullptr) {
        return -1;
    }
    IDeckLinkIPFlowIterator* it = nullptr;
    if (g_ipx[index]->GetDeckLinkIPFlowIterator(&it) != S_OK || it == nullptr) {
        return -1;
    }
    int32_t enabled = 0;
    IDeckLinkIPFlow* flow = nullptr;
    while (it->Next(&flow) == S_OK) {
        int64_t dir = -1;
        IDeckLinkIPFlowAttributes* attrs = nullptr;
        if (flow->QueryInterface(IID_IDeckLinkIPFlowAttributes, reinterpret_cast<void**>(&attrs)) == S_OK &&
            attrs != nullptr) {
            attrs->GetInt(bmdDeckLinkIPFlowDirection, &dir);
            attrs->Release();
        }
        if (dir == bmdDeckLinkIPFlowDirectionOutput) {
            if (flow->Enable() == S_OK) {
                enabled++;
            } else if (failed != nullptr) {
                (*failed)++;
            }
        }
        flow->Release();
    }
    it->Release();
    return enabled;
}

}  // extern "C"
