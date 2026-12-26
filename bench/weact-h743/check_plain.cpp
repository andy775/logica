// Tests of the sketch's plain C++ on the computer, no board needed:
//   c++ -std=c++17 -Wall -Wextra bench/weact-h743/check_plain.cpp -o /tmp/check_plain && /tmp/check_plain
#include <stdio.h>

#include <initializer_list>

#include "weact_h743/fast.h"
#include "weact_h743/timed.h"
#include "weact_h743/wires.h"

static int failed = 0;

static void same(const char* what, unsigned long got, unsigned long wanted) {
  if (got == wanted) return;
  printf("%s: %lx, not %lx\n", what, got, wanted);
  failed++;
}

static void wires_are_judged() {
  uint32_t ns[wires::LINES];
  for (uint32_t& one : ns) one = 25000;
  ns[2] = 1900;     // a resistor on the board pulls it up
  ns[5] = 1000000;  // stayed low
  ns[7] = 200000;   // in between
  ns[9] = wires::CONNECTED_NS;
  ns[10] = wires::OPEN_NS;
  wires::Found found = wires::judge(ns, 0xFFFFFFFFUL, 1UL << 2, true);
  same("connected", found.connected, 0xFFFFFB5BUL);
  same("open", found.open, 0x420);
  same("unsure", found.unsure, 0x84);
  // an analyser whose inputs were never measured: no line is called open
  found = wires::judge(ns, 0x0000FFFFUL, 0, false);
  same("connected of 16", found.connected, 0xFB5F);
  same("open without limits", found.open, 0);
  same("unsure without limits", found.unsure, 0x4A0);
  // lines left out are in none of the three
  found = wires::judge(ns, 1, 0, true);
  same("one line", found.connected | found.open | found.unsure, 1);
}

static void timed_steps_are_read() {
  struct {
    const char* line;
    timed::Ask ask;
    uint32_t steps;
    bool loop;
  } const lines[] = {
      {"", timed::Ask::Play, 0, false},           {" LOOP", timed::Ask::Play, 0, true},
      {" LOAD 100", timed::Ask::Load, 100, false}, {" LOAD", timed::Ask::Wrong, 0, false},
      {" LOAD 0", timed::Ask::Wrong, 0, false},    {" LOAD 5 5", timed::Ask::Wrong, 0, false},
      {" LOOP 5", timed::Ask::Wrong, 0, false},    {" 1000000", timed::Ask::Wrong, 0, false},
  };
  for (const auto& one : lines) {
    const timed::Command got = timed::parse(one.line);
    if (got.ask == one.ask && got.steps == one.steps && got.loop == one.loop) continue;
    printf("PLAY TIMED%s was read wrong\n", one.line);
    failed++;
  }
}

static void timed_steps_keep_their_length() {
  const uint32_t lengths[] = {20, 21, 65535, 65536, 65537, 131072, 131073, 1000000, timed::MAX_TICKS};
  for (const uint32_t ticks : lengths) {
    uint32_t sum = 0;
    for (uint32_t i = 0; i < timed::parts_of(ticks); i++) {
      const uint32_t part = timed::part_ticks(ticks, i);
      if (part < timed::MIN_TICKS || part > timed::PERIOD_TICKS) same("a part of a step", part, 0);
      sum += part;
    }
    same("a step's parts together", sum, ticks);
  }
  same("too short", timed::right_length(19), false);
  same("the shortest", timed::right_length(20), true);
  same("the longest", timed::right_length(timed::MAX_TICKS), true);
  same("a bit that is for later", timed::right_length(0x01000100), false);
  for (uint32_t ports = 1; ports <= 3; ports++) {
    const uint32_t bytes = timed::stride(ports) * (4 * ports + 2);
    same("fits the memory", bytes <= play::WORDS * 4, true);
    same("the DMA can count it", timed::stride(ports) <= play::DMA_MOST, true);
  }
}

static void pulses_are_read() {
  struct {
    const char* line;
    fast::PulseAsk ask;
    uint32_t high[2];
    bool once;
    uint32_t shortest;
  } const lines[] = {
      {" 1000 1", fast::PulseAsk::Start, {1, 1}, false, 1},
      {" 1000 100 103", fast::PulseAsk::Start, {100, 103}, false, 100},
      {" 1000 999 ONCE", fast::PulseAsk::Start, {999, 999}, true, 999},
      {" 1000 999", fast::PulseAsk::Start, {999, 999}, false, 1},
      {" 65536 5 6 ONCE", fast::PulseAsk::Start, {5, 6}, true, 5},
      {" STOP", fast::PulseAsk::Stop, {0, 0}, false, 0},
      {" STATUS", fast::PulseAsk::Status, {0, 0}, false, 0},
  };
  for (const auto& one : lines) {
    const fast::Pulse got = fast::parse_pulse(one.line);
    if (got.ask != one.ask || got.high[0] != one.high[0] || got.high[1] != one.high[1] || got.once != one.once ||
        (got.ask == fast::PulseAsk::Start && fast::shortest(got) != one.shortest)) {
      printf("PULSE%s was read wrong\n", one.line);
      failed++;
    }
  }
  for (const char* line : {"", " 1000", " 65537 5", " 1 1", " 100 100", " 100 0", " 100 5 100", " 100 5 6 7", " 100 ONCE",
                           " 100 5 ONCE 6", " 100 5 6 ONCE 7", " STOP now", " ONCE"}) {
    if (fast::parse_pulse(line).ask != fast::PulseAsk::Wrong) {
      printf("PULSE%s was taken\n", line);
      failed++;
    }
  }
}

static void fast_clocks_are_near() {
  same("133 million", fast::clock_for(133333333).hz(), 133333333);
  same("125 million", fast::clock_for(125000000).hz(), 125000000);
  same("100 million", fast::clock_for(100000000).hz(), 100000000);
  same("2 million", fast::clock_for(2000000).hz(), 2000000);
  for (uint32_t hz = fast::MIN_HZ; hz <= fast::MAX_HZ; hz += 99991) {
    const fast::Clock clock = fast::clock_for(hz);
    const uint32_t off = clock.hz() > hz ? clock.hz() - hz : hz - clock.hz();
    if (off > hz / 100 || clock.hz() > fast::MAX_HZ || clock.n < 39 || clock.n > 160 || clock.r > 128) {
      same("a clock near", clock.hz(), hz);
    }
  }
}

static void fast_steps_reach_their_inputs() {
  uint32_t inputs = 0;
  uint32_t colours = 0;
  for (uint32_t i = 0; i < fast::FAST_COUNT; i++) {
    inputs |= 1UL << fast::FAST_INPUTS[i];
    colours |= fast::colour(1UL << i);
    same("one input, one bit", fast::packed(1UL << fast::FAST_INPUTS[i]), 1UL << i);
  }
  same("the eight inputs", inputs, fast::FAST_MASK);
  same("each has its own colour", __builtin_popcount(colours), fast::FAST_COUNT);
  same("others are left out", fast::packed(~fast::FAST_MASK), 0);
  same("too few steps", fast::right_steps(60), false);
  same("too many steps", fast::right_steps(4096), false);
  same("not a multiple of 4", fast::right_steps(66), false);
  same("the most steps", fast::right_steps(4092), true);
}

int main() {
  pulses_are_read();
  fast_clocks_are_near();
  fast_steps_reach_their_inputs();
  timed_steps_are_read();
  timed_steps_keep_their_length();
  wires_are_judged();
  printf(failed ? "FAILED\n" : "passed\n");
  return failed != 0;
}
