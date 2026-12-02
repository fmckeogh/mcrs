//! MCRS repeater for the SenseCAP Solar Node P1 and P1-Pro with a USB CDC
//! terminal. It uses the P1-Pro's L76K GPS receiver, and a temperature and
//! humidity sensor on the Grove port, when they are fitted.
#![no_std]
#![no_main]

extern crate alloc;

use defmt_rtt as _;
use embassy_futures::join::join;
use embassy_nrf::{
    bind_interrupts, buffered_uarte,
    gpio::{Input, Level, Output, OutputDrive, Pull},
    nvmc::Nvmc,
    peripherals,
    rng::Rng,
    spim::{self, Spim},
    twim::{self, Twim},
};
use embassy_time::Delay;
use embedded_alloc::LlffHeap as Heap;
use embedded_hal_bus::spi::ExclusiveDevice;
use mcrs_nrf::{
    HEAP_SIZE, NrfPlatform, NrfStorage,
    battery::{BatteryConfig, NrfBattery},
    gps::NrfGps,
    sensors::NrfSensors,
    sleep, usb_console,
};
use mcrs_repeater::{
    Repeater,
    app::config::AppConfig,
    platform::{
        NoDisplay,
        led::{GpioLed, PinState},
    },
};
use mcrs_sx1262::{BoardConfig, Sx1262, TcxoCtrlVoltage};
use mcrs_temp_humidity::TempHumidity;
use panic_probe as _;

const MODEL: &str = "SenseCAP Solar Node P1";
/// Telemetry channel for the Grove temperature and humidity sensor. Channel 1
/// is the nRF52840's own temperature.
const GROVE_SENSOR_CHANNEL: u8 = 2;

#[global_allocator]
static HEAP: Heap = Heap::empty();

bind_interrupts!(struct Irqs {
    TEMP => embassy_nrf::temp::InterruptHandler;
    USBD => embassy_nrf::usb::InterruptHandler<peripherals::USBD>;
    CLOCK_POWER => embassy_nrf::usb::vbus_detect::InterruptHandler;
    SAADC => embassy_nrf::saadc::InterruptHandler;
    TWISPI0 => twim::InterruptHandler<peripherals::TWISPI0>;
    TWISPI1 => spim::InterruptHandler<peripherals::TWISPI1>;
    UARTE0 => buffered_uarte::InterruptHandler<peripherals::UARTE0>;
});

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    unsafe {
        embedded_alloc::init!(HEAP, HEAP_SIZE);
    }

    let mut config = embassy_nrf::config::Config::default();
    config.lfclk_source = embassy_nrf::config::LfclkSource::ExternalXtal;
    // Solar P1 (XIAO nRF52840 Plus) has the external components for the VDD DC/DC converter.
    config.dcdc.reg1 = true;
    let p = embassy_nrf::init(config);

    // The P1-Pro's GPS receiver is powered while GNSS_ENABLE (P1.05) is high,
    // and runs while GNSS_WAKEUP (P0.02) is high. Keep it off, including
    // through a low-voltage sleep, until the repeater starts it.
    let gps_power = Output::new(p.P1_05, Level::Low, OutputDrive::Standard);
    let gps_wake = Output::new(p.P0_02, Level::Low, OutputDrive::Standard);

    let mut nss = Output::new(p.P0_04, Level::High, OutputDrive::Standard);
    let mut reset = Output::new(p.P0_28, Level::Low, OutputDrive::Standard);
    let mut rx_enable = Output::new(p.P0_05, Level::Low, OutputDrive::Standard);

    let mut battery = NrfBattery::new(
        p.SAADC,
        Irqs,
        p.P0_31,
        Some(Output::new(p.P0_14, Level::Low, OutputDrive::Standard)),
        BatteryConfig::xiao(),
    );
    let mut storage = NrfStorage::new(Nvmc::new(p.NVMC));
    sleep::check_startup_voltage(&mut battery, &mut storage).await;
    storage.initialize();
    reset.set_high();

    let mut usb_config = embassy_usb::Config::new(0x2886, 0x0059);
    usb_config.manufacturer = Some("Seeed Studio");
    usb_config.product = Some("MCRS SenseCAP Solar Node P1");
    let serial = alloc::format!(
        "{:08X}{:08X}",
        embassy_nrf::pac::FICR.deviceid(1).read(),
        embassy_nrf::pac::FICR.deviceid(0).read()
    );
    usb_config.serial_number = Some(&serial);
    let mut usb_buffers = usb_console::UsbBuffers::new();
    let (mut usb, mut console) = usb_console::build_console(
        AppConfig::load_console_enabled(&mut storage),
        || {
            embassy_nrf::usb::Driver::new(
                p.USBD,
                Irqs,
                embassy_nrf::usb::vbus_detect::HardwareVbusDetect::new(Irqs),
            )
        },
        usb_config,
        &mut usb_buffers,
    );

    let dio1 = Input::new(p.P0_03, Pull::Down);
    let busy = Input::new(p.P0_29, Pull::None);

    let mut spi_config = spim::Config::default();
    spi_config.frequency = spim::Frequency::M2;
    let mut spim = Spim::new(p.TWISPI1, Irqs, p.P1_13, p.P1_14, p.P1_15, spi_config);
    let spi = ExclusiveDevice::new(&mut spim, &mut nss, Delay).unwrap();

    let mut radio = Sx1262::new(
        spi,
        &mut reset,
        dio1,
        busy,
        Some(&mut rx_enable),
        Delay,
        BoardConfig {
            tcxo_ctrl: Some(TcxoCtrlVoltage::Ctrl1V8),
            use_dcdc: true,
        },
    );
    let platform = NrfPlatform::new(MODEL, Rng::new_blocking(p.RNG));

    let mut led = GpioLed::new(
        Output::new(p.P0_15, Level::Low, OutputDrive::Standard),
        PinState::High,
    )
    .unwrap();
    let mut display = NoDisplay;
    let mut button = Input::new(p.P1_07, Pull::Up);

    // The Grove port has SDA on P0.09 and SCL on P0.10.
    let mut twim_config = twim::Config::default();
    twim_config.sda_pullup = true;
    twim_config.scl_pullup = true;
    // EasyDMA cannot send commands that the compiler has placed in flash.
    let mut twim_ram_buffer = [0u8; 16];
    let twim = Twim::new(
        p.TWISPI0,
        Irqs,
        p.P0_09,
        p.P0_10,
        twim_config,
        &mut twim_ram_buffer,
    );
    let mut sensors = (
        NrfSensors(embassy_nrf::temp::Temp::new(p.TEMP, Irqs)),
        TempHumidity::new(twim, Delay, GROVE_SENSOR_CHANNEL),
    );

    let mut gps = NrfGps::new(
        p.UARTE0,
        p.TIMER1,
        p.PPI_CH0,
        p.PPI_CH1,
        p.PPI_GROUP0,
        // GNSS_TX (P1.12) to our RX, and our TX to GNSS_RX (P1.11)
        p.P1_12,
        p.P1_11,
        Irqs,
        gps_power,
        Some(gps_wake),
    );

    let repeater = Repeater::new(
        platform,
        storage,
        &mut radio,
        &mut console,
        &mut display,
        &mut button,
        &mut battery,
        &mut sensors,
        &mut led,
    );
    let context = repeater.context();
    let sleep_request = repeater
        .run(
            true,
            join(
                async {
                    if let Some(usb) = &mut usb {
                        usb.run().await;
                    }
                },
                gps.run(context),
            ),
        )
        .await;
    if let Some(usb) = &mut usb {
        usb.disable().await;
    }
    // Keep `gps` alive while asleep, so that its pins hold the receiver off.
    gps.power_off();
    let lowvoltage = context.with_config(|config| config.lowvoltage()).await;
    battery.shutdown();
    let radio_asleep = sleep::shutdown_radio(&mut radio).await;
    drop(radio);
    rx_enable.set_low();
    drop(spim);
    drop(sensors);
    if !radio_asleep {
        reset.set_low();
    }
    sleep::enter(sleep_request, lowvoltage, &mut battery).await
}
