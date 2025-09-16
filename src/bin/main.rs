#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]

use defmt::{debug, info};
use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::{self, Input, InputConfig, Level, Output, OutputConfig, Pull};

use esp_hal::timer::systimer::SystemTimer;
use esp_hal::{
    clock::CpuClock,
    ram,
    rtc_cntl::sleep::{RtcioWakeupSource, WakeupLevel},
};

use esp32c3_embassy::cell::*;
use {esp_backtrace as _, esp_println as _};

use esp_hal::rtc_cntl::Rtc;

/// RTC Fast memory survives deep sleep.
#[ram(rtc_fast)]
static BOOT_COUNT: SyncUnsafeCell<u32> = SyncUnsafeCell::new(0);

// This creates a default app-descriptor required by the esp-idf bootloader.
// For more information see: <https://docs.espressif.com/projects/esp-idf/en/stable/esp32/api-reference/system/app_image_format.html#application-description>
esp_bootloader_esp_idf::esp_app_desc!();

// You need a panic handler. Usually, you you would use esp_backtrace, panic-probe, or
// something similar, but you can also bring your own like this:
// #[panic_handler]
// fn panic(_: &core::panic::PanicInfo) -> ! {
//     esp_hal::system::software_reset()
// }

type LedType = Mutex<CriticalSectionRawMutex, Option<Output<'static>>>;
type InputType = Mutex<CriticalSectionRawMutex, Option<Input<'static>>>;
static LED1: LedType = Mutex::new(None); // Green, movement
static LED2: LedType = Mutex::new(None); // Red, Hall
static INPUT1: InputType = Mutex::new(None); // Movement / accelerometer input

#[esp_hal_embassy::main]
async fn main(spawner: Spawner) -> ! {
    let _ = spawner;
    let boot_ts = Instant::now();
    // config and peripherals
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    let led1: Output<'_> = Output::new(peripherals.GPIO1, Level::Low, OutputConfig::default());
    let led2 = Output::new(peripherals.GPIO2, Level::Low, OutputConfig::default());
    // wakeup configuration
    let pin3 = peripherals.GPIO3; // movement (accelerometer) input INPUT1
    let mut pin4 = peripherals.GPIO4; // hall input INPUT2
    let ic = InputConfig::default().with_pull(Pull::Up);
    let p3_in = Input::new(pin3, ic);
    let p4_in = Input::new(pin4.reborrow(), ic);
    // esp_hal_delay.delay_millis(100 as u32);
    let pin3_asserted;
    let pin4_asserted;
    *(LED1.lock().await) = Some(led1);
    *(LED2.lock().await) = Some(led2);
    *(INPUT1.lock().await) = Some(p3_in);

    {
        let input_1 = INPUT1.lock().await;
        if input_1.as_ref().unwrap().is_low() {
            pin3_asserted = true;
        } else {
            pin3_asserted = false;
        }
        if p4_in.is_low() {
            pin4_asserted = true;
        } else {
            pin4_asserted = false;
        }
    }

    // embassy init
    let timer0 = SystemTimer::new(peripherals.SYSTIMER);
    esp_hal_embassy::init(timer0.alarm0);
    info!("Embassy initialized!");

    // delay
    Timer::after(Duration::from_millis(1000)).await;

    // Boot counter
    // SAFETY: This is the only place where a mutable reference is taken
    let boot_count: Option<&'static mut _> = unsafe { BOOT_COUNT.get().as_mut() };
    let boot_count: &'static mut _ = unsafe { boot_count.unwrap_unchecked() };
    *boot_count += 1;
    info!("This is boot #{}", boot_count);

    let mut onboard_led = Output::new(peripherals.GPIO7, Level::High, OutputConfig::default());

    onboard_led.set_high();
    Timer::after(Duration::from_millis(10)).await;
    onboard_led.set_low();

    embassy_futures::join::join(
        async {
            if pin3_asserted {
                // blink_n_times(&LED1, 2, 500).await
                indicate_5s_movement(&LED1, &INPUT1, boot_ts).await
            }
        },
        async {
            if pin4_asserted {
                blink_n_times(&LED2, 4, 500).await
            }
        },
    )
    .await;

    let mut pin3_stolen = unsafe { esp_hal::peripherals::GPIO3::steal() };

    let wakeup_pins: &mut [(&mut dyn gpio::RtcPinWithResistors, WakeupLevel)] = &mut [
        (&mut pin3_stolen, WakeupLevel::Low),
        (&mut pin4, WakeupLevel::Low),
    ];
    let rtcio = RtcioWakeupSource::new(wakeup_pins);

    info!("Entering deep sleep");
    let mut rtc = Rtc::new(peripherals.LPWR);
    onboard_led.set_high();
    // keep the last delay for easier MCU flashing
    Timer::after(Duration::from_millis(1500)).await;
    onboard_led.set_low();
    rtc.sleep_deep(&[
        // &_timer_wakeup_source,
        &rtcio,
    ]);
}

// #[embassy_executor::task(pool_size = 2)]
async fn blink_n_times(led: &'static LedType, count: usize, period: usize) {
    let mut led_locked = led.lock().await;
    for _i in 0..count {
        if let Some(pin_ref) = led_locked.as_mut() {
            pin_ref.set_high();
            Timer::after(Duration::from_millis(period as u64)).await;
            pin_ref.set_low();
            Timer::after(Duration::from_millis(period as u64)).await;
        }
    }
}

// #[embassy_executor::task]
// assuming the accelerometer asserts its Interrupt pin on each movement
async fn indicate_5s_movement(
    led: &'static LedType,
    in_pin: &'static InputType,
    start_ts: Instant,
) {
    let mut input1 = in_pin.lock().await;
    let input1 = input1.as_mut().unwrap();
    let mut led = led.lock().await;
    let led = led.as_mut().unwrap();
    let mut rising_edge_counter = 0;

    loop {
        let mut rising_edge_detected = false;
        embassy_futures::select::select(
            async {
                input1.wait_for_rising_edge().await;
                rising_edge_detected = true;
                rising_edge_counter += 1;
            },
            async {
                Timer::after(Duration::from_secs(10)).await; //timeout
            },
        )
        .await;
        if rising_edge_detected {
            if rising_edge_counter > 2
                && Instant::now() - start_ts > embassy_time::Duration::from_secs(5)
            {
                for _i in 0..2 {
                    led.set_high();
                    Timer::after(Duration::from_millis(200)).await;
                    led.set_low();
                    Timer::after(Duration::from_millis(200)).await;
                }
                break; // indication sequence completed
            }
        } else {
            break; // timeout
        }
    }
}
