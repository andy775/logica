// The outputs that are too fast for the DMA: pulses by two timers, and eight outputs by the display controller.
// Neither is used for anything else here; the board's own display hangs on SPI4.
//
// Both take over only pins that OUT made outputs, and give them back as outputs that are low.

#pragma once

#include "fast.h"

namespace fast {

enum class Sends : uint8_t { Nothing, Pulses, Steps };
Sends sends = Sends::Nothing;
uint32_t taken = 0;  // the inputs whose pins are taken over
Pulse pulse = {};
uint8_t steps[MAX_STEPS] __attribute__((aligned(32)));
uint32_t step_count = 0;  // 0: nothing loaded
uint32_t step_hz = 0;
uint32_t too_late = 0;  // how often the controller found no data in time or an error, as far as seen

struct Taken {
  uint8_t input;
  GPIO_TypeDef* port;
  uint8_t bit;
  uint8_t function;
};
const Taken PULSE_PINS[] = {{21, GPIOE, 5, 4}, {22, GPIOE, 6, 4}, {30, GPIOB, 14, 2}, {31, GPIOB, 15, 2}};
const Taken STEP_PINS[] = {{3, GPIOD, 3, 14},  {6, GPIOD, 6, 14},  {10, GPIOD, 10, 14}, {20, GPIOE, 4, 14},
                           {21, GPIOE, 5, 14}, {22, GPIOE, 6, 14}, {26, GPIOB, 10, 14}, {27, GPIOB, 11, 14}};

template <size_t N>
void take(const Taken (&pins)[N], uint32_t inputs) {
  taken = 0;
  for (const Taken& pin : pins) {
    if (!(inputs & (1UL << pin.input))) continue;
    if (pin.bit < 8) {
      LL_GPIO_SetAFPin_0_7(pin.port, 1UL << pin.bit, pin.function);
    } else {
      LL_GPIO_SetAFPin_8_15(pin.port, 1UL << pin.bit, pin.function);
    }
    LL_GPIO_SetPinMode(pin.port, 1UL << pin.bit, LL_GPIO_MODE_ALTERNATE);
    taken |= 1UL << pin.input;
  }
}

template <size_t N>
void give_back(const Taken (&pins)[N]) {
  for (const Taken& pin : pins) {
    if (!(taken & (1UL << pin.input))) continue;
    pin.port->BSRR = 1UL << (pin.bit + 16);
    LL_GPIO_SetPinMode(pin.port, 1UL << pin.bit, LL_GPIO_MODE_OUTPUT);
  }
}

void stop() {
  if (sends == Sends::Pulses) {
    give_back(PULSE_PINS);
    TIM15->CR1 = TIM12->CR1 = 0;
    TIM15->BDTR = 0;
    TIM15->CCER = TIM12->CCER = 0;
  } else if (sends == Sends::Steps) {
    give_back(STEP_PINS);
    LTDC->GCR = 0;
    LTDC->IER = 0;
    __HAL_RCC_LTDC_CLK_DISABLE();
    __HAL_RCC_PLL3_DISABLE();
  }
  taken = 0;
  sends = Sends::Nothing;
}

void set_up_timer(TIM_TypeDef* timer) {
  timer->CR1 = pulse.once ? TIM_CR1_OPM : 0;
  timer->CR2 = 0;
  timer->SMCR = 0;
  timer->DIER = 0;
  timer->PSC = 0;
  timer->ARR = pulse.period - 1;
  timer->CCMR1 = 7UL << TIM_CCMR1_OC1M_Pos | 7UL << TIM_CCMR1_OC2M_Pos;  // high from the compare value on
  timer->CCR1 = pulse.period - pulse.high[0];
  timer->CCR2 = pulse.period - pulse.high[1];
  timer->CNT = 0;
  timer->EGR = TIM_EGR_UG;
  timer->SR = 0;
  timer->CCER = TIM_CCER_CC1E | TIM_CCER_CC2E;
}

void start_pulses(const Pulse& wanted, uint32_t inputs) {
  __HAL_RCC_TIM15_CLK_ENABLE();
  __HAL_RCC_TIM12_CLK_ENABLE();
  pulse = wanted;
  set_up_timer(TIM15);
  set_up_timer(TIM12);
  TIM15->BDTR = TIM_BDTR_MOE;
  take(PULSE_PINS, inputs);  // both timers stand still with their outputs low
  sends = Sends::Pulses;
  noInterrupts();
  TIM15->CR1 |= TIM_CR1_CEN;
  TIM12->CR1 |= TIM_CR1_CEN;
  interrupts();
}

// How many clocks into its picture the controller is.
uint32_t place() {
  const uint32_t at = LTDC->CPSR;
  return (at & 0xFFFF) * (step_count + GAP) + (at >> 16);
}

// Whether the controller runs at `step_hz`: how far it gets in 5 ms, by the processor's clock. Both come from one
// crystal, so it must be right to the few steps that reading takes.
bool runs_right() {
  const uint32_t picture = (step_count + GAP) * (ROUNDS + GAP);
  noInterrupts();
  const uint32_t from = place();
  const uint32_t start = DWT->CYCCNT;
  interrupts();
  delay(5);
  noInterrupts();
  const uint32_t to = place();
  const uint32_t cycles = DWT->CYCCNT - start;
  interrupts();
  const uint32_t went = (to + picture - from) % picture;
  const uint32_t due = static_cast<uint32_t>(static_cast<uint64_t>(cycles) * step_hz / SystemCoreClock % picture);
  const uint32_t off = (went + picture - due) % picture;
  return off < 200 || off > picture - 200;
}

// Notes what the controller complains about.
void watch() {
  if (sends != Sends::Steps) return;
  const uint32_t flags = LTDC->ISR & (LTDC_ISR_FUIF | LTDC_ISR_TERRIF);
  if (flags == 0) return;
  LTDC->ICR = flags;
  too_late++;
}

bool start_steps(const Clock& clock, uint32_t inputs) {
  RCC_PeriphCLKInitTypeDef wanted = {};
  wanted.PeriphClockSelection = RCC_PERIPHCLK_LTDC;
  wanted.PLL3.PLL3M = HSE_VALUE / STEP_HZ;
  wanted.PLL3.PLL3N = clock.n;
  wanted.PLL3.PLL3P = 2;
  wanted.PLL3.PLL3Q = 2;
  wanted.PLL3.PLL3R = clock.r;
  wanted.PLL3.PLL3RGE = RCC_PLL3VCIRANGE_2;
  wanted.PLL3.PLL3VCOSEL = RCC_PLL3VCOWIDE;
  if (HAL_RCCEx_PeriphCLKConfig(&wanted) != HAL_OK) return false;
  step_hz = clock.hz();
  __HAL_RCC_LTDC_CLK_ENABLE();
  __HAL_RCC_LTDC_FORCE_RESET();
  __HAL_RCC_LTDC_RELEASE_RESET();
  SCB_CleanDCache_by_Addr(reinterpret_cast<uint32_t*>(steps), sizeof(steps));
  // A line is the signal, and the shortest edges the controller can do around it.
  LTDC->SSCR = 0;
  LTDC->BPCR = 1UL << 16 | 1;
  LTDC->AWCR = (1 + step_count) << 16 | (1 + ROUNDS);
  LTDC->TWCR = (2 + step_count) << 16 | (2 + ROUNDS);
  LTDC_Layer1->WHPCR = (1 + step_count) << 16 | 2;
  LTDC_Layer1->WVPCR = (1 + ROUNDS) << 16 | 2;
  LTDC_Layer1->PFCR = 5;  // a byte a dot, which picks its colour from the table
  LTDC_Layer1->CACR = 255;
  LTDC_Layer1->BFCR = 0x405;  // as the table has it, nothing mixed in
  LTDC_Layer1->CFBAR = reinterpret_cast<uint32_t>(steps);
  LTDC_Layer1->CFBLR = step_count + 7;  // the next line is 0 bytes further: the same again
  LTDC_Layer1->CFBLNR = ROUNDS;
  for (uint32_t i = 0; i < 256; i++) LTDC_Layer1->CLUTWR = i << 24 | colour(i);
  LTDC_Layer1->CR = LTDC_LxCR_CLUTEN | LTDC_LxCR_LEN;
  LTDC->SRCR = LTDC_SRCR_IMR;
  LTDC->IER = LTDC_IER_FUIE | LTDC_IER_TERRIE;  // the flags need it; the processor is not interrupted
  LTDC->GCR = LTDC_GCR_LTDCEN;
  sends = Sends::Steps;
  too_late = 0;
  LTDC->ICR = LTDC_ICR_CFUIF | LTDC_ICR_CTERRIF;
  if (!runs_right()) {
    stop();
    return false;
  }
  watch();
  take(STEP_PINS, inputs);
  return true;
}

}  // namespace fast
