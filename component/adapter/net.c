// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
// Included by adapter.c. Ethernet packets cross only explicit component
// exports; the component imports no host networking capability.
#define NET_FRAME (14u + 65535u)
#define NET_PACKETS 32u
struct net_packet {
  uint32_t len;
  uint8_t bytes[NET_FRAME];
};
static struct net_packet net_rx[NET_PACKETS], net_tx[NET_PACKETS];
static uint32_t net_rx_head, net_rx_count, net_tx_head, net_tx_count;
static uint32_t net_attached, net_probed, net_registered;
static uint32_t net_result[2];
static uint8_t net_scratch[NET_FRAME];
static void net_irq(void) {
  if (irq_addr)
    put32(irq_addr, get32(irq_addr) | (1u << 2));
}
EXPORT uint32_t adapter_net_pending(void) { return net_rx_count; }
EXPORT uint32_t snapshot_net_idle(void) { return !net_attached; }
EXPORT int64_t wasm_driver_net_init(uint64_t mac) {
  net_probed = 1;
  if (!net_attached)
    return -19;
  if (mac > UINT32_MAX || !valid(mac, 6))
    return -22;
  net_registered = 1;
  const uint8_t addr[6] = {0x52, 0x54, 0x00, 0x12, 0x34, 0x56};
  for (uint32_t i = 0; i < 6; i++)
    ptr(mac)[i] = addr[i];
  return 0;
}
EXPORT int64_t wasm_driver_net_send(uint64_t data, uint64_t len) {
  if (!net_attached)
    return -19;
  if (len > NET_FRAME || data > UINT32_MAX || !valid(data, len))
    return -22;
  if (net_tx_count == NET_PACKETS)
    return -11;
  struct net_packet *packet =
      &net_tx[(net_tx_head + net_tx_count) % NET_PACKETS];
  packet->len = len;
  copy((uint32_t)(uintptr_t)packet->bytes, data, len);
  net_tx_count++;
  return len;
}
EXPORT uint64_t wasm_driver_net_rx_len(void) {
  return net_rx_count ? net_rx[net_rx_head].len : 0;
}
EXPORT uint64_t wasm_driver_net_recv(uint64_t data, uint64_t max) {
  if (!net_rx_count)
    return 0;
  struct net_packet *packet = &net_rx[net_rx_head];
  uint32_t len = packet->len;
  uint32_t take = max < len ? max : len;
  if (data && (data > UINT32_MAX || !valid(data, take)))
    return 0;
  if (data)
    copy(data, (uint32_t)(uintptr_t)packet->bytes, take);
  net_rx_head = (net_rx_head + 1) % NET_PACKETS;
  net_rx_count--;
  return len;
}
CANON("net-enable") uint32_t net_enable(void) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  if (net_probed && !net_registered)
    return vs_return(16, 0);
  net_attached = 1;
  return vs_return(0, 0);
}
CANON("net-detach") uint32_t net_detach(void) {
  if (snapshot_locked()) return vs_snapshot_busy();
  if (net_tx_count || net_rx_count) return vs_return(16, 0);
  net_attached = 0;
  return vs_return(0, 0);
}
CANON("net-input") uint32_t net_input(uint32_t data, uint32_t len) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  if (!net_attached)
    return vs_return(19, 0);
  if (len < 14 || len > NET_FRAME || !valid(data, len))
    return vs_return(22, 0);
  if (net_rx_count == NET_PACKETS)
    return vs_return(11, 0);
  struct net_packet *packet =
      &net_rx[(net_rx_head + net_rx_count) % NET_PACKETS];
  packet->len = len;
  copy((uint32_t)(uintptr_t)packet->bytes, data, len);
  net_rx_count++;
  net_irq();
  return vs_return(0, 0);
}
CANON("net-output") uint32_t net_output(void) {
  static const uint32_t locked_empty[2] = {0, 0};
  if (snapshot_locked())
    return (uint32_t)(uintptr_t)locked_empty;
  net_result[0] = (uint32_t)(uintptr_t)net_scratch;
  net_result[1] = 0;
  if (net_tx_count) {
    struct net_packet *packet = &net_tx[net_tx_head];
    net_result[1] = packet->len;
    copy(net_result[0], (uint32_t)(uintptr_t)packet->bytes, packet->len);
    net_tx_head = (net_tx_head + 1) % NET_PACKETS;
    net_tx_count--;
  }
  return (uint32_t)(uintptr_t)net_result;
}
