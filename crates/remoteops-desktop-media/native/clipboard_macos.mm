#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <deque>
#include <memory>
#include <mutex>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

namespace roclip {
using Bytes = std::vector<unsigned char>;
constexpr size_t MaxPacket = 256 * 1024;
constexpr size_t BlockSize = 64 * 1024;
constexpr size_t MaxPng = 32 * 1024 * 1024;
enum Kind : unsigned char { Text = 1, Files, Pull, Block, Clear, Hello, Update, ImageStart, ImageChunk };

inline bool validImageSize(size_t w, size_t h) {
    return w > 0 && h > 0 && w <= 8192 && h <= 8192 && uint64_t(w) * h <= 16 * 1024 * 1024;
}

template <class T>
void put(Bytes& b, T n) {
    for (size_t i = 0; i < sizeof(T); ++i) b.push_back(static_cast<unsigned char>(n >> (8 * i)));
}

inline void putString(Bytes& b, const std::string& s) {
    put<uint32_t>(b, static_cast<uint32_t>(s.size()));
    b.insert(b.end(), s.begin(), s.end());
}

struct Reader {
    const Bytes& b;
    size_t at = 1;
    template <class T>
    T number() {
        if (at > b.size() || sizeof(T) > b.size() - at) throw std::invalid_argument("short packet");
        T value = 0;
        for (size_t i = 0; i < sizeof(T); ++i) value |= static_cast<T>(b[at++]) << (8 * i);
        return value;
    }
    std::string string() {
        auto n = number<uint32_t>();
        if (n > b.size() - at) throw std::invalid_argument("short string");
        std::string result(reinterpret_cast<const char*>(b.data() + at), n);
        at += n;
        return result;
    }
};

// 仅接受单帧且尺寸在安全上限内的有效 PNG。
bool validatePngData(const unsigned char* data, size_t size) {
    if (!data || size == 0 || size > MaxPng) return false;
    CFDataRef cfData = CFDataCreateWithBytesNoCopy(kCFAllocatorDefault, data, static_cast<CFIndex>(size), kCFAllocatorNull);
    if (!cfData) return false;
    CGImageSourceRef source = CGImageSourceCreateWithData(cfData, nullptr);
    CFRelease(cfData);
    if (!source) return false;
    bool ok = false;
    if (CGImageSourceGetCount(source) == 1) {
        CFStringRef type = CGImageSourceGetType(source);
        if (type && CFStringCompare(type, CFSTR("public.png"), 0) == kCFCompareEqualTo) {
            CFDictionaryRef props = CGImageSourceCopyPropertiesAtIndex(source, 0, nullptr);
            if (props) {
                CFNumberRef widthRef = static_cast<CFNumberRef>(CFDictionaryGetValue(props, kCGImagePropertyPixelWidth));
                CFNumberRef heightRef = static_cast<CFNumberRef>(CFDictionaryGetValue(props, kCGImagePropertyPixelHeight));
                int64_t w = 0, h = 0;
                if (widthRef && heightRef &&
                    CFNumberGetValue(widthRef, kCFNumberSInt64Type, &w) &&
                    CFNumberGetValue(heightRef, kCFNumberSInt64Type, &h) &&
                    w > 0 && h > 0 && validImageSize(static_cast<size_t>(w), static_cast<size_t>(h))) {
                    CGImageRef image = CGImageSourceCreateImageAtIndex(source, 0, nullptr);
                    if (image) {
                        ok = validImageSize(CGImageGetWidth(image), CGImageGetHeight(image));
                        CGImageRelease(image);
                    }
                }
                CFRelease(props);
            }
        }
    }
    CFRelease(source);
    return ok;
}

Bytes copyPasteboardPng(NSPasteboard* pb) {
    if (NSData* pngData = [pb dataForType:NSPasteboardTypePNG]) {
        const auto len = static_cast<size_t>(pngData.length);
        const auto* ptr = static_cast<const unsigned char*>(pngData.bytes);
        if (validatePngData(ptr, len)) {
            return Bytes(ptr, ptr + len);
        }
    }
    NSData* tiffData = [pb dataForType:NSPasteboardTypeTIFF];
    if (!tiffData || tiffData.length == 0 || tiffData.length > static_cast<NSUInteger>(MaxPng * 2)) return {};
    CGImageSourceRef source = CGImageSourceCreateWithData((__bridge CFDataRef)tiffData, nullptr);
    if (!source) return {};
    Bytes result;
    if (CGImageSourceGetCount(source) >= 1) {
        CFDictionaryRef props = CGImageSourceCopyPropertiesAtIndex(source, 0, nullptr);
        bool sizeOk = false;
        if (props) {
            CFNumberRef widthRef = static_cast<CFNumberRef>(CFDictionaryGetValue(props, kCGImagePropertyPixelWidth));
            CFNumberRef heightRef = static_cast<CFNumberRef>(CFDictionaryGetValue(props, kCGImagePropertyPixelHeight));
            int64_t w = 0, h = 0;
            if (widthRef && heightRef &&
                CFNumberGetValue(widthRef, kCFNumberSInt64Type, &w) &&
                CFNumberGetValue(heightRef, kCFNumberSInt64Type, &h) &&
                w > 0 && h > 0 && validImageSize(static_cast<size_t>(w), static_cast<size_t>(h))) {
                sizeOk = true;
            }
            CFRelease(props);
        }
        if (sizeOk) {
            CGImageRef image = CGImageSourceCreateImageAtIndex(source, 0, nullptr);
            if (image) {
                if (validImageSize(CGImageGetWidth(image), CGImageGetHeight(image))) {
                    CFMutableDataRef outData = CFDataCreateMutable(kCFAllocatorDefault, 0);
                    if (outData) {
                        CGImageDestinationRef dest = CGImageDestinationCreateWithData(outData, CFSTR("public.png"), 1, nullptr);
                        if (dest) {
                            CGImageDestinationAddImage(dest, image, nullptr);
                            if (CGImageDestinationFinalize(dest)) {
                                auto len = static_cast<size_t>(CFDataGetLength(outData));
                                if (len > 0 && len <= MaxPng) {
                                    const auto* ptr = CFDataGetBytePtr(outData);
                                    result.assign(ptr, ptr + len);
                                }
                            }
                            CFRelease(dest);
                        }
                        CFRelease(outData);
                    }
                }
                CGImageRelease(image);
            }
        }
    }
    CFRelease(source);
    return result;
}

struct Channel {
    std::mutex mutex;
    std::condition_variable changed;
    std::atomic<bool> live{true};
    std::deque<Bytes> outgoing, incoming;

    void cancel() {
        std::lock_guard guard(mutex);
        live = false;
        outgoing.clear();
        incoming.clear();
        changed.notify_all();
    }
    bool send(Bytes b) {
        std::lock_guard guard(mutex);
        if (!live || outgoing.size() >= 16 || b.size() > MaxPacket) return false;
        outgoing.push_back(std::move(b));
        return true;
    }
    bool receive(Bytes b) {
        if (b.empty() || b.size() > MaxPacket) return false;
        std::lock_guard guard(mutex);
        if (!live || incoming.size() >= 16) return false;
        incoming.push_back(std::move(b));
        changed.notify_all();
        return true;
    }
};

class ClipboardWorker {
    std::shared_ptr<Channel> ch;
    NSInteger seen = 0;
    bool modern = false, imageWaiting = false;
    uint64_t localRevision = 0, peerRevision = 0;
    Bytes sending, receiving, readyImage;
    size_t sent = 0, expected = 0;
    NSInteger receivingSequence = 0;

    void cancelImage() {
        receiving = {};
        readyImage = {};
        expected = 0;
    }

    // 同一方向的消息有序；记录对方已经观察到的本地复制代次，迟到的旧选择不能覆盖新复制。
    bool sendSelection(Bytes packet) {
        if (!modern) return ch->send(std::move(packet));
        Bytes update{Update};
        put(update, localRevision + 1);
        put(update, peerRevision);
        if (packet.size() + update.size() > MaxPacket) packet = {Clear};
        update.insert(update.end(), packet.begin(), packet.end());
        if (!ch->send(std::move(update))) return false;
        ++localRevision;
        return true;
    }

    void pumpImage() {
        if (sending.empty() || !ch->live) return;
        Bytes block{ImageChunk};
        put(block, localRevision);
        put<uint32_t>(block, static_cast<uint32_t>(sent));
        auto count = std::min<size_t>(BlockSize, sending.size() - sent);
        block.insert(block.end(), sending.begin() + sent, sending.begin() + sent + count);
        if (!ch->send(std::move(block))) return;
        sent += count;
        if (sent == sending.size()) sending = {};
    }

    void publishImage(NSPasteboard* pb) {
        if (readyImage.empty()) return;
        std::lock_guard lease(ch->mutex);
        if (!ch->live || [pb changeCount] != receivingSequence) {
            cancelImage();
            return;
        }
        NSData* data = [NSData dataWithBytes:readyImage.data() length:readyImage.size()];
        if (data) {
            [pb clearContents];
            [pb setData:data forType:NSPasteboardTypePNG];
            seen = [pb changeCount];
        }
        cancelImage();
    }

    void sample(NSPasteboard* pb) {
        NSInteger seq = [pb changeCount];
        if (seq == seen || !ch->live) return;
        cancelImage();
        sending = {};
        sent = 0;
        imageWaiting = false;

        Bytes packet{Clear};
        NSArray<NSPasteboardType>* types = [pb types];
        bool hasFile = [types containsObject:NSPasteboardTypeFileURL];
        bool hasImage = [types containsObject:NSPasteboardTypePNG] || [types containsObject:NSPasteboardTypeTIFF];
        bool hasText = [types containsObject:NSPasteboardTypeString];

        if (hasFile) {
            // macOS 端暂不支持按需文件流同步，清空远端引用以避免陈旧内容。
            packet = {Clear};
        } else if (hasImage) {
            if (modern) {
                sending = copyPasteboardPng(pb);
                if ([pb changeCount] != seq) {
                    sending = {};
                    return;
                }
                if (!sending.empty()) {
                    packet = {ImageStart};
                    put<uint32_t>(packet, static_cast<uint32_t>(sending.size()));
                }
            } else {
                imageWaiting = true;
            }
        } else if (hasText) {
            NSString* text = [pb stringForType:NSPasteboardTypeString];
            if (text) {
                NSData* utf8 = [text dataUsingEncoding:NSUTF8StringEncoding];
                if (utf8 && utf8.length <= MaxPacket - 5) {
                    const auto* bytes = static_cast<const char*>(utf8.bytes);
                    std::string s(bytes ? bytes : "", static_cast<size_t>(utf8.length));
                    if (s.find('\0') == std::string::npos) {
                        packet = {Text};
                        putString(packet, s);
                    }
                }
            }
        }
        if (sendSelection(std::move(packet))) {
            seen = seq;
        } else {
            sending = {};
        }
    }

    void servePull(Reader& r) {
        (void)r.number<uint64_t>();
        (void)r.number<uint32_t>();
        (void)r.number<uint64_t>();
        auto req = r.number<uint64_t>();
        auto length = r.number<uint32_t>();
        if (r.at != r.b.size() || length > BlockSize || !length) return;
        Bytes reply{Block};
        put(reply, req);
        reply.push_back(0);
        ch->send(std::move(reply));
    }

    bool apply(NSPasteboard* pb, const Bytes& b) {
        if (b.front() == Hello) {
            if (!modern && b.size() == 1) {
                modern = true;
                if (imageWaiting) --seen;
            }
            return true;
        }
        Reader envelope{b};
        if (b.front() == Update) {
            if (!modern) return true;
            auto revision = envelope.number<uint64_t>();
            auto acknowledged = envelope.number<uint64_t>();
            if (revision <= peerRevision || envelope.at >= b.size()) return true;
            if (acknowledged != localRevision || [pb changeCount] != seen) {
                peerRevision = revision;
                cancelImage();
                return true;
            }
            Bytes payload(b.begin() + envelope.at, b.end());
            cancelImage();
            if (payload.front() == ImageStart) {
                Reader size{payload};
                auto total = size.number<uint32_t>();
                if (total && total <= MaxPng && size.at == payload.size()) {
                    expected = total;
                    receivingSequence = seen;
                }
            } else if (payload.front() == Text || payload.front() == Files || payload.front() == Clear) {
                if (!applyPayload(pb, payload)) return false;
            }
            peerRevision = revision;
            sending = {};
            return true;
        }
        if (b.front() == ImageChunk) {
            auto id = envelope.number<uint64_t>();
            auto offset = envelope.number<uint32_t>();
            auto count = b.size() - envelope.at;
            if (!expected || id != peerRevision) return true;
            if ([pb changeCount] != receivingSequence || !count || count > BlockSize ||
                offset != receiving.size() || count > expected - receiving.size()) {
                cancelImage();
                return true;
            }
            receiving.insert(receiving.end(), b.begin() + envelope.at, b.end());
            if (receiving.size() == expected) {
                if (validatePngData(receiving.data(), receiving.size())) {
                    readyImage = std::move(receiving);
                }
                receiving = {};
                expected = 0;
            }
            return true;
        }
        if (modern && localRevision && (b.front() == Text || b.front() == Files || b.front() == Clear)) return true;
        return applyPayload(pb, b);
    }

    bool applyPayload(NSPasteboard* pb, const Bytes& b) {
        Reader r{b};
        if (b[0] == Pull) {
            servePull(r);
            return true;
        }
        if (b[0] == Clear || b[0] == Files) {
            return true;
        }
        if (b[0] == Text) {
            auto s = r.string();
            if (r.at != b.size() || s.find('\0') != std::string::npos) return true;
            NSString* text = [[NSString alloc] initWithBytes:s.data() length:s.size() encoding:NSUTF8StringEncoding];
            if (!text) return true;
            if (modern && [pb changeCount] != seen) return true;
            if (!ch->live) return false;
            [pb clearContents];
            if (![pb setString:text forType:NSPasteboardTypeString]) return false;
            seen = [pb changeCount];
            return true;
        }
        return true;
    }

public:
    explicit ClipboardWorker(std::shared_ptr<Channel> state) : ch(std::move(state)) {
        @autoreleasepool {
            seen = [[NSPasteboard generalPasteboard] changeCount];
        }
    }

    void run() {
        ch->send({Hello});
        Bytes pending;
        unsigned failures = 0;
        while (ch->live) {
            @autoreleasepool {
                NSPasteboard* pb = [NSPasteboard generalPasteboard];
                if (pending.empty()) {
                    std::lock_guard lock(ch->mutex);
                    if (!ch->incoming.empty()) {
                        pending = std::move(ch->incoming.front());
                        ch->incoming.pop_front();
                        failures = 0;
                    }
                }
                try {
                    if (ch->live) sample(pb);
                    if (!pending.empty() && (apply(pb, pending) || ++failures >= 12)) pending.clear();
                    if (ch->live) {
                        publishImage(pb);
                        pumpImage();
                    }
                } catch (const std::invalid_argument&) {
                    pending.clear();
                    seen = [pb changeCount];
                }
            }
            std::unique_lock lock(ch->mutex);
            if (!ch->live) break;
            if (ch->incoming.empty() && pending.empty()) {
                auto waitMs = sending.empty() ? std::chrono::milliseconds(18) : std::chrono::milliseconds(6);
                ch->changed.wait_for(lock, waitMs, [&] { return !ch->live || !ch->incoming.empty(); });
            }
        }
    }
};

using Shared = std::shared_ptr<Channel>;
}  // namespace roclip

using namespace roclip;

extern "C" void* ro_clip_new() noexcept {
    try {
        auto ch = std::make_shared<Channel>();
        auto result = std::make_unique<Shared>(ch);
        std::thread([ch] {
            try {
                ClipboardWorker worker(ch);
                worker.run();
            } catch (...) {
            }
            ch->cancel();
        }).detach();
        return result.release();
    } catch (...) {
        return nullptr;
    }
}

extern "C" void ro_clip_free(void* raw) noexcept {
    if (raw) {
        auto ch = static_cast<Shared*>(raw);
        (*ch)->cancel();
        delete ch;
    }
}

extern "C" int ro_clip_take(void* raw, unsigned char* out, int cap) noexcept {
    if (!raw || !out || cap <= 0) return -1;
    auto& ch = **static_cast<Shared*>(raw);
    std::lock_guard lock(ch.mutex);
    if (!ch.live) return -1;
    if (ch.outgoing.empty()) return 0;
    auto& b = ch.outgoing.front();
    if (b.size() > size_t(cap)) return -1;
    int n = static_cast<int>(b.size());
    memcpy(out, b.data(), b.size());
    ch.outgoing.pop_front();
    return n;
}

extern "C" int ro_clip_push(void* raw, const unsigned char* data, int n) noexcept {
    if (!raw || !data || n < 1 || n > int(MaxPacket)) return -1;
    try {
        return (**static_cast<Shared*>(raw)).receive(Bytes(data, data + n)) ? 0 : -1;
    } catch (...) {
        return -1;
    }
}
