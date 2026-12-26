// What PULSE and FAST take: their words, limits and clocks. Plain C++, so that check_plain.cpp tests it on the
// computer. fast_out.h does it with the chip.
#pragma once

#include <stdint.h>

#include "play.h"

namespace fast {

// The shortest lone level that leaves a pin as long as it should be, or one tick off, in ticks of 1/240 us and for
// EDGES 0 to 3 (measured on IN21, IN22, IN30 and IN31, 2026-12-26). At EDGES 0 a low of 4 ticks vanished on IN22.
constexpr uint32_t SHORTEST[] = {5, 3, 1, 1};

// ---- PULSE: two timers with two outputs each -----------------------------------------------------------------

constexpr uint32_t PULSE_INPUTS = 1UL << 21 | 1UL << 22 | 1UL << 30 | 1UL << 31;
constexpr uint32_t LONGEST_PERIOD = 65536;

enum class PulseAsk : uint8_t { Start, Stop, Status, Wrong };

struct Pulse {
  PulseAsk ask;
  uint32_t period;   // ticks
  uint32_t high[2];  // ticks high at the end of each period: IN21 and IN30, IN22 and IN31
  bool once;
};

inline Pulse parse_pulse(const char* rest) {
  Pulse wrong = {PulseAsk::Wrong, 0, {0, 0}, false};
  play::Word words[5] = {};
  for (play::Word& word : words) word = play::next_word(rest);
  if (words[0].length == 0) return wrong;
  if (words[1].length == 0) {
    if (play::is(words[0], "STOP")) wrong.ask = PulseAsk::Stop;
    if (play::is(words[0], "STATUS")) wrong.ask = PulseAsk::Status;
    return wrong;
  }
  if (words[4].length > 0) return wrong;
  Pulse pulse = {PulseAsk::Start, play::number(words[0]), {play::number(words[1]), 0}, false};
  play::Word last = words[2];
  pulse.high[1] = pulse.high[0];
  if (last.length > 0 && !play::is(last, "ONCE")) {
    pulse.high[1] = play::number(last);
    last = words[3];
  } else if (words[3].length > 0) {
    return wrong;
  }
  pulse.once = play::is(last, "ONCE");
  if (last.length > 0 && !pulse.once) return wrong;
  if (pulse.period < 2 || pulse.period > LONGEST_PERIOD) return wrong;
  for (const uint32_t high : pulse.high) {
    if (high == 0 || high >= pulse.period) return wrong;
  }
  return pulse;
}

// The shortest level in it. A single pulse has no second one, so its pause does not count.
inline uint32_t shortest(const Pulse& pulse) {
  uint32_t least = pulse.period;
  for (const uint32_t high : pulse.high) {
    if (high < least) least = high;
    if (!pulse.once && pulse.period - high < least) least = pulse.period - high;
  }
  return least;
}

// ---- FAST: the display controller -----------------------------------------------------------------------------

constexpr uint32_t FAST_COUNT = 8;
constexpr uint8_t FAST_INPUTS[FAST_COUNT] = {3, 6, 10, 20, 21, 22, 26, 27};
constexpr uint32_t FAST_MASK = 1UL << 3 | 1UL << 6 | 1UL << 10 | 7UL << 20 | 3UL << 26;
constexpr uint32_t MIN_STEPS = 64;
constexpr uint32_t MAX_STEPS = 4092;  // a line has at most 4096 clocks, and GAP of them are not ours
constexpr uint32_t GAP = 3;           // steps with all eight low behind each round
constexpr uint32_t ROUNDS = 2044;     // after so many rounds comes a pause of GAP rounds
constexpr uint32_t MIN_HZ = 2000000;
constexpr uint32_t MAX_HZ = 133333333;

// The clock is 5 MHz * n / r. Its oscillator runs from 192 to 836 MHz (DS12110).
constexpr uint32_t STEP_HZ = 5000000;
struct Clock {
  uint32_t n;
  uint32_t r;
  uint32_t hz() const { return static_cast<uint32_t>(static_cast<uint64_t>(STEP_HZ) * n / r); }
};

// The nearest clock that is not above `hz` by more than rounding.
inline Clock clock_for(uint32_t hz) {
  Clock best = {39, 128};
  uint32_t least = UINT32_MAX;
  for (uint32_t r = 1; r <= 128; r++) {
    const uint32_t n = static_cast<uint32_t>((static_cast<uint64_t>(hz) * r + STEP_HZ / 2) / STEP_HZ);
    if (n < 39 || n > 160) continue;
    const Clock clock = {n, r};
    const uint32_t off = clock.hz() > hz ? clock.hz() - hz : hz - clock.hz();
    if (off < least && clock.hz() <= MAX_HZ) {
      least = off;
      best = clock;
    }
  }
  return best;
}

// The highest rate at which every single step of a random signal left the pins, for EDGES 0 to 3 (2026-12-26). At
// EDGES 0 the first ones vanish at 50 million, at EDGES 1 some become doubtful at 120 million.
constexpr uint32_t FASTEST[] = {40000000, 100000000, MAX_HZ, MAX_HZ};

inline bool right_steps(uint32_t steps) { return steps >= MIN_STEPS && steps <= MAX_STEPS && steps % 4 == 0; }

// The byte the display controller sends for a step: one bit for each of FAST_INPUTS.
inline uint8_t packed(uint32_t levels) {
  uint8_t byte = 0;
  for (uint32_t i = 0; i < FAST_COUNT; i++) byte |= static_cast<uint8_t>((levels >> FAST_INPUTS[i] & 1) << i);
  return byte;
}

// The colour for a byte: the bit of red, green or blue that each input's pin has (DS12110, alternate function 14).
constexpr uint8_t COLOUR_BIT[FAST_COUNT] = {8 + 7, 2, 3, 0, 8 + 0, 8 + 1, 8 + 4, 8 + 5};
inline uint32_t colour(uint32_t byte) {
  uint32_t rgb = 0;
  for (uint32_t i = 0; i < FAST_COUNT; i++) rgb |= (byte >> i & 1) << COLOUR_BIT[i];
  return rgb;
}

}  // namespace fast
