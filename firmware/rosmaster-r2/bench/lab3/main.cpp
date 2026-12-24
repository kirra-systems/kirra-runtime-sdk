#include "handshake.hpp"
extern "C" int r2_app_main() {
    uart_bench::Mmio bus;
    static handshake::Peer peer;
    if (!uart_bench::init(bus)) for (;;) {}
    peer.begin(bus);
    for (;;) peer.step(bus);
}
