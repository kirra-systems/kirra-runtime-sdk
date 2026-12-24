#pragma once
#include "uart_irq.hpp"
#include "r2/protocol/wire.hpp"
#include "r2/protocol/mac.hpp"
#include <algorithm>
#include <cstring>

namespace handshake {
namespace p = r2::protocol;
namespace crypto = p::internal;
using Key = std::array<std::uint8_t, 32>;
// R2 standalone 256 KiB profile. The linker excludes both private pages.
constexpr std::uintptr_t provision = 0x0803f000U, journal = 0x0803f800U;
constexpr std::uintptr_t fmc = 0x40022000U, timer = 0x40000800U;

inline bool read_device_key(Key& dest) {
    const auto* record = reinterpret_cast<const volatile std::uint8_t*>(provision);
    std::array<std::uint8_t,40> data{};
    for (unsigned i=0;i<data.size();++i) data[i]=record[i];
    if (std::memcmp(data.data(),"KR2KEY01",8)!=0) return false;
    crypto::Sha256Ctx ctx{};
    crypto::sha256_init(ctx);
    crypto::sha256_update(ctx,data.data(),data.size());
    const auto digest=crypto::sha256_finalize(ctx);
    for (unsigned i=0;i<32;++i) if (digest[i]!=record[40+i]) return false;
    std::copy_n(data.begin()+8,32,dest.begin());
    return !std::all_of(dest.begin(),dest.end(),[](auto n){return n==0;}) &&
           !std::all_of(dest.begin(),dest.end(),[](auto n){return n==255;});
}

inline std::uint32_t reserve_boot(uart_bench::Mmio& bus) {
    auto* slots=reinterpret_cast<volatile std::uint16_t*>(journal);
    unsigned next=1024;
    for (unsigned i=0;i<1024;++i) {
        const unsigned value=slots[i];
        if (value==0xffffU) {
            if (next==1024) next=i;
        } else if (value!=0U || next!=1024) return 0;
    }
    if (next==1024 || (bus.read(fmc+12)&1U)) return 0;
    if (bus.read(fmc+16)&0x80U) {
        bus.write(fmc+4,0x45670123U);
        bus.write(fmc+4,0xcdef89abU);
    }
    if (bus.read(fmc+16)!=0U) return 0;
    bus.write(fmc+12,0x34U);
    bus.write(fmc+16,1U);
    slots[next]=0U;
    while (bus.read(fmc+12)&1U) {}
    const auto status=bus.read(fmc+12);
    bus.write(fmc+16,0U);
    bus.write(fmc+16,0x80U);
    if ((status&0x34U)!=0x20U || slots[next]!=0U || !(bus.read(fmc+16)&0x80U)) return 0;
    return next+1U;
}

inline bool start_report_timer(uart_bench::Mmio& bus) {
    // Require HSI SYSCLK, AHB and both APBs undivided.
    if ((bus.read(0x40021004U)&0x3fffU)!=0U) return false;
    constexpr std::uintptr_t apb1enr=0x4002101cU;
    bus.write(apb1enr,bus.read(apb1enr)|4U);
    (void)bus.read(apb1enr);
    bus.write(timer,0U);
    bus.write(timer+0x20U,0U);  // all output channels disabled
    bus.write(timer+0x28U,7999U);
    bus.write(timer+0x2cU,40U);
    bus.write(timer+0x14U,1U);
    bus.write(timer+0x10U,0U);
    bus.write(timer,1U);
    return true;
}

// 0=waiting, 1=await host confirmation, 2=confirmed, 3=provider unavailable
extern "C" { volatile std::uint32_t bench_handshake_state{}; }

inline void put32(std::uint8_t* dest, const std::uint32_t n) {
    for (unsigned i=0; i<4; ++i) dest[i] = static_cast<std::uint8_t>(n >> (8U*i));
}
inline Key hash(const std::uint8_t* a, std::size_t na, const std::uint8_t* b, std::size_t nb) {
    crypto::Sha256Ctx c{};
    crypto::sha256_init(c);
    crypto::sha256_update(c,a,na);
    crypto::sha256_update(c,b,nb);
    return crypto::sha256_finalize(c);
}
// HKDF-SHA256 expansion for one 32-byte output block (RFC 5869).
template<std::size_t N> Key expand(const Key& prk, const char (&label)[N]) {
    std::array<std::uint8_t,N> info{};
    std::copy_n(label,N-1U,info.begin());
    info.back()=1U;
    return crypto::bench_hmac_full(prk,info.data(),info.size());
}

// Linker symbol immediately after the last byte loaded from this binary.
extern "C" const std::uint8_t lab_flash_end[];
inline Key firmware_digest() {
    constexpr std::uintptr_t base = 0x08000000U;
    const auto end = reinterpret_cast<std::uintptr_t>(lab_flash_end);
    crypto::Sha256Ctx ctx{};
    crypto::sha256_init(ctx);
    crypto::sha256_update(ctx, reinterpret_cast<const std::uint8_t*>(base), end - base);
    return crypto::sha256_finalize(ctx);
}

class Peer {
    Key device_{}, inbound_{}, outbound_{}, transcript_{};
    std::uint32_t counter_{};
    std::uint32_t attempt_{}; // monotonic within this boot, including unfinished exchanges
    std::array<std::uint8_t,p::kMaximumEncodedFrame> rx_{};
    std::size_t used_{}, sent_{};
    bool discard_{false};
    p::EncodedFrame tx_{};

    static void init_encoder_timers(uart_bench::Mmio& bus) {
        constexpr std::uintptr_t apb1enr = 0x4002101cU;
        constexpr std::uintptr_t pa_crl = 0x40010800U, pa_crh = pa_crl + 4U;
        constexpr std::uintptr_t pb_crl = 0x40010c00U;
        bus.write(uart_bench::apb2enr, bus.read(uart_bench::apb2enr) | 0x0dU); // AFIO, A, B
        bus.write(apb1enr, bus.read(apb1enr) | 3U); // TIM2, TIM3
        (void)bus.read(apb1enr);
        // TIM2 partial remap 1 (PA15/PB3); TIM3 default (PA6/PA7).
        // Explicit SWJ setting releases JTAG pins and keeps SWD enabled.
        bus.write(uart_bench::mapr, (bus.read(uart_bench::mapr) & ~0x07000f00U) | 0x02000100U);
        bus.write(pa_crh, (bus.read(pa_crh) & ~0xf0000000U) | 0x40000000U);
        bus.write(pb_crl, (bus.read(pb_crl) & ~0x0000f000U) | 0x00004000U);
        bus.write(pa_crl, (bus.read(pa_crl) & ~0xff000000U) | 0x44000000U);
        for (const std::uintptr_t base : {0x40000000U, 0x40000400U}) {
            bus.write(base, 0U);
            bus.write(base + 0x20U, 0U);       // disable captures before choosing inputs
            bus.write(base + 0x28U, 0U);       // PSC
            bus.write(base + 0x2cU, 0xffffU);  // ARR
            bus.write(base + 0x18U, 0x01a1U);  // direct TI1/TI2, IC1F=10, no prescaling
            bus.write(base + 0x08U, 3U);       // encoder mode 3, both inputs
            bus.write(base + 0x20U, 0x11U);    // positive polarities, both captures enabled
            bus.write(base + 0x14U, 1U);       // update prescaler
            bus.write(base + 0x10U, 0U);       // clear status
            bus.write(base + 0x24U, 0U);
            bus.write(base, 1U);               // start counter
        }
    }
    struct TimerCount {
        bool anchored{};
        std::uint16_t previous{};
        std::uint32_t position{}; // cumulative signed ticks, modulo 2^32 on the wire

        std::uint32_t sample(std::uint32_t counter) noexcept {
            const auto current = static_cast<std::uint16_t>(counter);
            if (anchored) {
                // Stock M1/M4 decrease as their timer advances. Use the shortest
                // signed difference on the ring; fewer than 32768 edges per sample.
                const auto raw = static_cast<std::uint16_t>(previous - current);
                const auto delta = raw < 32768U ? static_cast<std::int32_t>(raw)
                                                : static_cast<std::int32_t>(raw) - 65536;
                position += static_cast<std::uint32_t>(delta);
            }
            anchored = true;
            previous = current;
            return position;
        }
    };
    TimerCount left_timer_{}, right_timer_{};
    std::uint32_t last_sample_{};
    void report_encoders(uart_bench::Mmio& bus) {
        if (!(bus.read(timer+0x10U)&1U)) return;
        bus.write(timer+0x10U,0U);
        if (last_sample_ >= UINT32_MAX-2U) { bench_handshake_state=3U; return; }
        const auto sample=last_sample_+1U;
        p::Frame report{};
        report.type = p::MessageType::diagnostics;
        report.sequence = sample + 2U; // session confirmation used sequence two
        report.payload_length = 12U;
        std::memcpy(report.payload.data(), "ENC1", 4U);
        put32(report.payload.data() + 4U, left_timer_.sample(bus.read(0x40000024U)));
        put32(report.payload.data() + 8U, right_timer_.sample(bus.read(0x40000424U)));
        if (p::encode_authenticated(report, outbound_, tx_)) last_sample_ = sample;
    }

    void hello(const p::Frame& f) {
        if (f.type!=p::MessageType::hello || f.flags!=0U || f.sequence!=1U ||
            f.payload_length!=28U || f.payload[24]!=1U || f.payload[25]!=1U ||
            f.payload[26]!=192U || f.payload[27]!=0U) return;
        if (attempt_ == UINT32_MAX) {
            bench_handshake_state = 3U;
            return;
        }
        ++attempt_;
        // A validated new HELLO supersedes the earlier confirmation.
        bench_handshake_state = 1U;
        constexpr char label[]="R2CP-LAB3-MCU-NONCE";
        std::array<std::uint8_t,sizeof(label)-1U+8U+16U> material{};
        std::copy_n(label,sizeof(label)-1U,material.begin());
        put32(material.data()+sizeof(label)-1U,counter_);
        put32(material.data()+sizeof(label)-1U+4U,attempt_);
        std::copy_n(f.payload.data(),16U,material.end()-16);
        const auto nonce=crypto::hmac_sha256_truncated(device_,material.data(),material.size());
        Key salt{};
        std::copy_n(f.payload.data(),16U,salt.begin());
        std::copy(nonce.begin(),nonce.end(),salt.begin()+16);
        const auto prk=crypto::bench_hmac_full(salt,device_.data(),device_.size());
        inbound_=expand(prk,"R2CP-SBC-TO-MCU-V1");
        outbound_=expand(prk,"R2CP-MCU-TO-SBC-V1");

        p::Frame caps{};
        caps.type=p::MessageType::capabilities;
        caps.flags=2U; caps.sequence=1U; caps.payload_length=94U;
        auto* v=caps.payload.data();
        std::memcpy(v,"LAB3",4);
        std::copy(salt.begin(),salt.end(),v+4);
        put32(v+36,counter_); put32(v+40,0U); // zero actuation features
        put32(v+44,115200U);
        v[48]=192U; v[49]=0U; v[50]=0xffU; v[51]=0xffU; // unknown PCB/IMU
        // Three little-endian u16 project version components and the raw-image digest.
        constexpr std::array<std::uint16_t,3> version{LAB_VERSION_MAJOR, LAB_VERSION_MINOR, LAB_VERSION_PATCH};
        for (std::size_t i=0; i<version.size(); ++i) {
            v[52U+2U*i] = static_cast<std::uint8_t>(version[i]);
            v[53U+2U*i] = static_cast<std::uint8_t>(version[i] >> 8U);
        }
        const auto digest = firmware_digest();
        std::copy(digest.begin(), digest.end(), v+58);
        put32(v+90, attempt_);
        if (!p::encode_authenticated(caps,device_,tx_)) {
            bench_handshake_state = 3U;
            return;
        }
        transcript_=hash(rx_.data(),used_,tx_.bytes.data(),tx_.length);
    }
    void accept() {
        p::Frame in{};
        if (bench_handshake_state == 3U) return;
        if (p::decode_authenticated(rx_.data(),used_,device_,in) == p::DecodeStatus::ok) {
            hello(in);
            return;
        }
        if (bench_handshake_state == 1U) {
            if (p::decode_authenticated(rx_.data(),used_,inbound_,in)!=p::DecodeStatus::ok ||
                in.type!=p::MessageType::hello || in.sequence!=2U || in.flags!=0U ||
                in.payload_length!=36U || std::memcmp(in.payload.data(),"HFIN",4)!=0 ||
                std::memcmp(in.payload.data()+4,transcript_.data(),32)!=0) return;
            p::Frame finish{};
            finish.type=p::MessageType::capabilities; finish.flags=2U; finish.sequence=2U;
            finish.payload_length=36U;
            std::memcpy(finish.payload.data(),"MFIN",4);
            std::copy(transcript_.begin(),transcript_.end(),finish.payload.begin()+4);
            if (p::encode_authenticated(finish,outbound_,tx_)) {
                uart_bench::Mmio bus;
                bus.write(timer+0x14U,1U);
                bus.write(timer+0x10U,0U);
                last_sample_=0U;
                bench_handshake_state=2U;
            }
        }
    }
public:
    void begin(uart_bench::Mmio& bus) {
        if (!read_device_key(device_)) { bench_handshake_state=3U; return; }
        counter_=reserve_boot(bus);
        if (!counter_) { bench_handshake_state=3U; return; }
        init_encoder_timers(bus);
        if (!start_report_timer(bus)) { bench_handshake_state=3U; return; }
        uart_irq::enable(bus);
    }
    void step(uart_bench::Mmio& bus) {
        // A queued request may reuse the TX buffer only after this frame finishes.
        if (sent_<tx_.length) {
            if (uart_bench::try_write(bus,tx_.bytes[sent_])) ++sent_;
            if (sent_==tx_.length) { sent_=0U; tx_.length=0U; }
            return;
        }
        std::uint16_t entry{};
        if (!uart_irq::pop(entry)) {
            if (bench_handshake_state == 2U) report_encoders(bus);
            return;
        }
        const auto byte = static_cast<std::uint8_t>(entry);
        if (entry & uart_irq::gap_before) { discard_=true; used_=0U; }
        if (byte!=0U) {
            if (used_>=rx_.size()-1U) discard_=true;
            if (!discard_) rx_[used_++]=byte;
        } else {
            if (!discard_ && used_>0U) { rx_[used_++]=0U; accept(); }
            discard_=false; used_=0U;
        }
    }
};
} // namespace handshake
