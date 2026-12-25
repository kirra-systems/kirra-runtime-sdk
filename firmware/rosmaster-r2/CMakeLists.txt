cmake_minimum_required(VERSION 3.16...3.27)
project(kirra_rosmaster_r2_firmware VERSION 0.1.0 LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

option(R2_BUILD_TESTS "Build host-based unit and integration tests" ON)
option(R2_BUILD_SIMULATION "Build the deterministic host simulation" ON)
option(R2_ENABLE_SANITIZERS "Enable address and undefined-behavior sanitizers" OFF)
option(R2_ENABLE_COVERAGE "Enable GCC/Clang coverage instrumentation" OFF)
option(R2_BUILD_FUZZERS "Build the libFuzzer decoder target (requires a Clang toolchain)" OFF)

# When cross-compiling for the MCU target (see cmake/arm-none-eabi-cortex-m3.cmake),
# only the portable r2_platform_core static library is built — the host tests,
# deterministic simulation and libFuzzer targets are host-only. This slice of
# #968 proves the safety core is freestanding-clean; the linker script, startup
# and target image are follow-up slices.
if(CMAKE_CROSSCOMPILING)
    set(R2_BUILD_TESTS OFF)
    set(R2_BUILD_SIMULATION OFF)
    set(R2_BUILD_FUZZERS OFF)
    set(R2_ENABLE_SANITIZERS OFF)
    set(R2_ENABLE_COVERAGE OFF)
    message(STATUS "R2: cross-compiling r2_platform_core for ${CMAKE_SYSTEM_PROCESSOR} (host targets disabled)")
endif()

add_library(r2_platform_core STATIC
    kinematics/src/ackermann.cpp
    control/src/motion_controller.cpp
    protocol/src/wire.cpp
    protocol/src/command_ack.cpp
    safety/src/safety_manager.cpp
    safety/src/wheel_monitor.cpp
    firmware/src/configuration.cpp
    firmware/src/control_loop.cpp
    firmware/src/runner.cpp
    firmware/src/safe_hal.cpp
)

target_include_directories(r2_platform_core PUBLIC
    hal/include
    kinematics/include
    control/include
    protocol/include
    diagnostics/include
    safety/include
    firmware/include
    bootloader/include
)

target_compile_features(r2_platform_core PUBLIC cxx_std_17)
target_compile_options(r2_platform_core PRIVATE
    -Wall -Wextra -Wpedantic -Werror -Wconversion -Wsign-conversion
    -Wshadow -Wdouble-promotion -Wformat=2 -Wundef
    -fno-exceptions -fno-rtti
)

if(R2_ENABLE_SANITIZERS AND CMAKE_CXX_COMPILER_ID MATCHES "Clang|GNU")
    target_compile_options(r2_platform_core PUBLIC -fsanitize=address,undefined -fno-omit-frame-pointer)
    target_link_options(r2_platform_core PUBLIC -fsanitize=address,undefined)
endif()

if(R2_ENABLE_COVERAGE AND CMAKE_CXX_COMPILER_ID MATCHES "Clang|GNU")
    target_compile_options(r2_platform_core PUBLIC --coverage -O0 -g)
    target_link_options(r2_platform_core PUBLIC --coverage)
endif()

# Flashable target images (cross-compile only). Both link the whole safety core
# plus the startup/vector table and the SafeHal safe-boot entry — identical in
# every respect EXCEPT the linker script (slot-A behind the bootloader vs. the
# standalone bring-up image at the reset base). The shared compile/link flags are
# factored into one function so the two images cannot drift (a future
# warning/ABI/GC change lands on both). Build/link + size verification only (the
# target-build CI lane size-checks r2_firmware_image against the 104 KiB slot);
# not run on silicon here. Host builds skip this entirely.
if(CMAKE_CROSSCOMPILING)
    find_program(R2_OBJCOPY arm-none-eabi-objcopy)
    find_program(R2_SIZE arm-none-eabi-size)

    # r2_add_firmware_image(<target> <linker_script> [entry sources...]): assemble
    # one image target from the common startup + flags. Without entry sources it
    # is the safe-boot application.
    function(r2_add_firmware_image target linker_script)
        set(entry ${ARGN})
        if(NOT entry)
            set(entry firmware/src/main_target.cpp firmware/src/status_led_stm32.cpp)
        endif()
        add_executable(${target} firmware/src/startup_stm32f103.cpp ${entry})
        target_link_libraries(${target} PRIVATE r2_platform_core)
        target_compile_options(${target} PRIVATE
            -Wall -Wextra -Wpedantic -Werror -Wconversion -Wsign-conversion
            -Wshadow -Wdouble-promotion -Wformat=2 -Wundef
            -fno-exceptions -fno-rtti
            # Single-core MCU, no hosted atexit: drop the thread-safe-static
            # guards and the __cxa_atexit/__dso_handle destructor registration
            # (main never returns, so local-static destructors never run anyway).
            -fno-threadsafe-statics -fno-use-cxa-atexit
        )
        target_link_options(${target} PRIVATE
            "-T${linker_script}"
            -nostartfiles
            --specs=nano.specs
            --specs=nosys.specs
            -Wl,--gc-sections
            "-Wl,-Map=${target}.map"
        )
        set_target_properties(${target} PROPERTIES
            SUFFIX ".elf"
            LINK_DEPENDS "${linker_script}")
        # Emit a raw .bin next to the .elf for flashing/inspection and report size.
        if(R2_OBJCOPY)
            add_custom_command(TARGET ${target} POST_BUILD
                COMMAND ${R2_OBJCOPY} -O binary
                        $<TARGET_FILE:${target}> ${target}.bin
                VERBATIM)
        endif()
        if(R2_SIZE)
            add_custom_command(TARGET ${target} POST_BUILD
                COMMAND ${R2_SIZE} $<TARGET_FILE:${target}>
                VERBATIM)
        endif()
    endfunction()

    # Slot-A production image (0x08006000, behind the bootloader).
    r2_add_firmware_image(r2_firmware_image
        "${CMAKE_CURRENT_SOURCE_DIR}/firmware/link/stm32f103rc_app_a.ld")

    # Standalone bring-up image (0x08000000, whole flash) — boots on bare silicon
    # with no bootloader; for first hardware bring-up (see docs/MCU_BRINGUP_DRILL.md).
    r2_add_firmware_image(r2_firmware_bringup
        "${CMAKE_CURRENT_SOURCE_DIR}/firmware/link/stm32f103rc_bringup.ld")

    # Bench images (see bench/README.md). Same startup, flags and linker script;
    # only the entry point differs. Never shipped and never slot images.
    r2_add_firmware_image(snapper_bench_encoder
        "${CMAKE_CURRENT_SOURCE_DIR}/firmware/link/stm32f103rc_bringup.ld"
        bench/encoder/main.cpp)
    r2_add_firmware_image(snapper_bench_drive
        "${CMAKE_CURRENT_SOURCE_DIR}/firmware/link/stm32f103rc_bringup.ld"
        bench/drive/main.cpp)
    target_include_directories(snapper_bench_drive PRIVATE drivers/include)
    # Driving firmware, first stage: real sensors and link, locked actuators. Uses the same
    # flash layout as the bench images and is not a slot image.
    r2_add_firmware_image(snapper_firmware
        "${CMAKE_CURRENT_SOURCE_DIR}/firmware/link/stm32f103rc_bringup.ld"
        boards/snapper/main.cpp firmware/src/status_led_stm32.cpp)
    target_include_directories(snapper_firmware PRIVATE drivers/include boards/snapper)
    # Watchdog test for R2-RS-014: locked actuators, hangs on command (bench/watchdog).
    r2_add_firmware_image(snapper_bench_watchdog
        "${CMAKE_CURRENT_SOURCE_DIR}/firmware/link/stm32f103rc_bringup.ld"
        bench/watchdog/main.cpp)
    target_include_directories(snapper_bench_watchdog PRIVATE drivers/include boards/snapper)
    foreach(bench snapper_bench_encoder snapper_bench_drive snapper_bench_watchdog
            snapper_firmware)
        target_compile_definitions(${bench} PRIVATE
            LAB_VERSION_MAJOR=${PROJECT_VERSION_MAJOR}
            LAB_VERSION_MINOR=${PROJECT_VERSION_MINOR}
            LAB_VERSION_PATCH=${PROJECT_VERSION_PATCH})
    endforeach()
    # An 8 MHz core has to finish a handshake inside the 250 ms watchdog.
    target_compile_options(snapper_bench_drive PRIVATE -O2)
    target_compile_options(snapper_firmware PRIVATE -O2)
    target_compile_options(snapper_bench_watchdog PRIVATE -O2)
endif()

if(R2_BUILD_TESTS)
    include(CTest)
    add_executable(r2_platform_tests tests/test_main.cpp)
    target_link_libraries(r2_platform_tests PRIVATE r2_platform_core)
    target_include_directories(r2_platform_tests PRIVATE fuzz)
    target_compile_options(r2_platform_tests PRIVATE
        -Wall -Wextra -Wpedantic -Werror -Wconversion -Wsign-conversion
        -Wshadow -Wdouble-promotion -Wformat=2 -Wundef
        -fno-exceptions -fno-rtti
    )
    add_test(NAME r2_platform_tests COMMAND r2_platform_tests)

    add_executable(r2_bench_tests tests/test_bench.cpp)
    target_link_libraries(r2_bench_tests PRIVATE r2_platform_core)
    target_include_directories(r2_bench_tests PRIVATE drivers/include bench/drive)
    target_compile_options(r2_bench_tests PRIVATE
        -Wall -Wextra -Wpedantic -Werror -Wconversion -Wsign-conversion
        -Wshadow -Wdouble-promotion -Wformat=2 -Wundef
        -fno-exceptions -fno-rtti
    )
    add_test(NAME r2_bench_tests COMMAND r2_bench_tests)

    add_executable(snapper_hal_tests tests/test_snapper_hal.cpp)
    target_link_libraries(snapper_hal_tests PRIVATE r2_platform_core)
    target_include_directories(snapper_hal_tests PRIVATE
        drivers/include boards/snapper simulation)
    target_compile_options(snapper_hal_tests PRIVATE
        -Wall -Wextra -Wpedantic -Werror -Wconversion -Wsign-conversion
        -Wshadow -Wdouble-promotion -Wformat=2 -Wundef
        -fno-exceptions -fno-rtti
    )
    add_test(NAME snapper_hal_tests COMMAND snapper_hal_tests)
endif()

if(R2_BUILD_SIMULATION)
    add_executable(r2_restore_probe simulation/restore_probe.cpp)
    target_link_libraries(r2_restore_probe PRIVATE r2_platform_core)
    if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
        add_executable(snapper_board simulation/snapper_board.cpp)
        target_link_libraries(snapper_board PRIVATE r2_platform_core)
        target_include_directories(snapper_board PRIVATE boards/snapper)
    endif()
    # Bad wheel encoders against the real speed loop: no missed fault, no false trip.
    add_executable(r2_wheel_monitor_sim simulation/wheel_monitor_sim.cpp)
    target_link_libraries(r2_wheel_monitor_sim PRIVATE r2_platform_core)
    if(R2_BUILD_TESTS)
        add_test(NAME r2_wheel_monitor_sim COMMAND r2_wheel_monitor_sim --quick)
    endif()
    add_executable(r2_deterministic_sim simulation/r2_sim.cpp)
    target_link_libraries(r2_deterministic_sim PRIVATE r2_platform_core)
    target_compile_options(r2_deterministic_sim PRIVATE
        -Wall -Wextra -Wpedantic -Werror -Wconversion -Wsign-conversion
        -Wshadow -Wdouble-promotion -Wformat=2 -Wundef
        -fno-exceptions -fno-rtti
    )
endif()

# libFuzzer decoder target. Coverage-guided fuzzing of the untrusted R2CP decode
# path; requires a Clang toolchain for -fsanitize=fuzzer. The per-PR firmware CI
# also exercises the same oracle deterministically under ASAN/UBSAN via the
# r2_platform_tests test_decode_fuzz sweep, so this target is opt-in (OFF by
# default) and driven by the dedicated decoder-fuzz CI job.
if(R2_BUILD_FUZZERS)
    if(NOT CMAKE_CXX_COMPILER_ID MATCHES "Clang")
        message(FATAL_ERROR "R2_BUILD_FUZZERS requires a Clang toolchain (-fsanitize=fuzzer)")
    endif()
    add_executable(r2_decode_fuzz
        fuzz/decode_fuzz_libfuzzer.cpp
        protocol/src/wire.cpp
    )
    target_include_directories(r2_decode_fuzz PRIVATE protocol/include fuzz)
    target_compile_features(r2_decode_fuzz PRIVATE cxx_std_17)
    target_compile_options(r2_decode_fuzz PRIVATE
        -Wall -Wextra -Wpedantic -Werror -Wconversion -Wsign-conversion
        -Wshadow -Wdouble-promotion -Wformat=2 -Wundef
        -fsanitize=fuzzer,address,undefined -fno-omit-frame-pointer
    )
    target_link_options(r2_decode_fuzz PRIVATE
        -fsanitize=fuzzer,address,undefined
    )
endif()
