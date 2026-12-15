#!/bin/sh
# Autolaunch supervisor for the custom rtos_core/mujina stack (Linux
# side). Runs under rcS, which uses a real busybox ash shell -- while
# loops work here, unlike RT-Smart's msh (see main.c's --ipc6loop
# comment for why the RTOS side has to loop internally in C instead).
#
# rtos_core.elf itself is launched separately by /sharefs/init.sh on
# the RTOS/big-core side (--ipc6loop, loops forever internally). This
# script only supervises the Linux-side processes.
APP=/mntapp/release/linux/app

# Ensure /tmp directory exists for transient runtime logs (RAM-based tmpfs).
# Logging to /tmp prevents high-frequency wear on SPI NAND flash (/mntapp UBIFS).
mkdir -p /tmp

# Clean up legacy flash files on /mntapp to prevent UBIFS ENOSPC exhaustion
rm -f $APP/fb_page /sharefs/fb_button.log /sharefs/nano3s_ui.log /sharefs/ble_setup.log /sharefs/harness.log 2>/dev/null || true
if [ -f /sharefs/biglog ] && [ ! -L /sharefs/biglog ]; then
    rm -f /sharefs/biglog 2>/dev/null || true
fi

# Truncate /sharefs/ipc6.log in-place if it grew past 1 MiB (e.g. from older firmware)
if [ -f /sharefs/ipc6.log ]; then
    IPC6_SIZE=$(wc -c /sharefs/ipc6.log 2>/dev/null | awk '{print $1}')
    if [ -n "$IPC6_SIZE" ] && [ "$IPC6_SIZE" -gt 1048576 ]; then
        : > /sharefs/ipc6.log
    fi
fi

# Ephemeral UI display page lives in RAM (tmpfs) to eliminate flash wear and avoid flash ENOSPC
if [ ! -f /tmp/fb_page ] || [ "$(cat /tmp/fb_page 2>/dev/null)" = "wifi-setup" ]; then
    echo "ixlogo" > /tmp/fb_page
fi

get_raw_iface_ip() {
    ip=$(ifconfig "$1" 2>/dev/null | grep 'inet addr:' | cut -d: -f2 | cut -d' ' -f1)
    if [ "$ip" = "0.0.0.0" ]; then
        ip=""
    fi
    printf '%s' "$ip"
}

eth0_has_carrier() {
    [ "$(cat /sys/class/net/eth0/carrier 2>/dev/null)" = "1" ]
}

get_iface_ip() {
    if [ "$1" = "eth0" ] && ! eth0_has_carrier; then
        return 0
    fi
    get_raw_iface_ip "$1"
}

get_active_ip() {
    ip=$(get_iface_ip eth0)
    if [ -n "$ip" ]; then
        printf '%s' "$ip"
        return 0
    fi
    get_iface_ip wlan0
}

ensure_eth0_dhcp() {
    if [ ! -d /sys/class/net/eth0 ]; then
        return 0
    fi
    ifconfig eth0 up 2>/dev/null || true
    raw_eth_ip=$(get_raw_iface_ip eth0)
    if eth0_has_carrier; then
        if [ -z "$raw_eth_ip" ]; then
            if [ -f /var/run/udhcpc.eth0.pid ]; then
                pid=$(cat /var/run/udhcpc.eth0.pid 2>/dev/null)
                if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
                    return 0
                fi
            fi
            udhcpc -i eth0 -b -p /var/run/udhcpc.eth0.pid >/dev/null 2>&1 &
        fi
    else
        # Link down / cable unplugged: release stale DHCP lease & eth0 route so wlan0 takes over.
        if [ -f /var/run/udhcpc.eth0.pid ]; then
            pid=$(cat /var/run/udhcpc.eth0.pid 2>/dev/null)
            if [ -n "$pid" ]; then
                kill "$pid" 2>/dev/null || true
            fi
            rm -f /var/run/udhcpc.eth0.pid
        fi
        if [ -n "$raw_eth_ip" ]; then
            ifconfig eth0 0.0.0.0 2>/dev/null || true
        fi
    fi
}

# [1] Start UI & Front Panel buttons IMMEDIATELY so the display illuminates
# and accepts user input without waiting for network/DHCP.
(
    while true; do
        /data/nano3s_ui > /tmp/nano3s_ui.log 2>&1
        sleep 3
    done
) &

(
    while true; do
        $APP/fb_button > /tmp/fb_button.log 2>&1
        sleep 3
    done
) &

# [2] Start BLE WiFi-setup provisioning server IMMEDIATELY so unprovisioned
# devices advertise as nan3s_XXXX right after Linux boots.
# Speaks raw HCI/ATT directly (no BlueZ/D-Bus) via HCI_CHANNEL_USER.
# Binary exits cleanly after 60s idle once wlan0 already has an IP address.
(
    while true; do
        if [ ! -d /sys/class/bluetooth/hci0 ]; then
            sleep 15
            continue
        fi
        hciconfig hci0 down 2>/dev/null
        /data/ble_setup > /tmp/ble_setup.log 2>&1
        sleep 3
    done
) &

# [3] Start power/fan idle-control harness (GPIO34 + fan pwm4 sysfs control)
(
    while true; do
        $APP/mujina_test_harness > /tmp/harness.log 2>&1
        sleep 3
    done
) &

# [4] Core 0 Miner daemon:
# Gated on eth0 or wlan0 acquiring an IP address and rtos_core IPC readiness.
# Does not block UI, button, or BLE provisioning.
(
    # Wait for eth0 or wlan0 IP address before starting miner daemon
    while true; do
        ensure_eth0_dhcp
        ip=$(get_active_ip)
        if [ -n "$ip" ]; then
            if [ "$(cat /tmp/fb_page 2>/dev/null)" = "wifi-setup" ]; then
                echo "nano3s" > /tmp/fb_page
            fi
            break
        fi
        sleep 2
    done

    # Give rtos_core.elf a moment to register its IPC service before first connect
    sleep 3

    while true; do
        MUJINA_NANO3S_ENABLE=1 MUJINA_NANO3S_POWER_TARGET_W=62.0 MUJINA_API_LISTEN=0.0.0.0:80 MUJINA_POOL_URL=stratum+tcp://ixtech-pool.xyz:3456 MUJINA_POOL_USER=YOUR_WALLET.YOUR_WORKER /data/mujina-minerd > /data/mujina-minerd.log 2>&1
        sleep 3
    done
) &

# [5] Log size watchdog:
# Checks mujina-minerd.log and /sharefs/ipc6.log every 5 minutes.
# Truncates /sharefs/ipc6.log in-place (>1 MiB) so O_APPEND writes from
# rtos_core resume at offset 0 and UBIFS blocks on /mntapp are freed.
(
    while true; do
        sleep 300
        if [ -f /data/mujina-minerd.log ]; then
            SIZE=$(wc -c /data/mujina-minerd.log 2>/dev/null | awk '{print $1}')
            if [ -n "$SIZE" ] && [ "$SIZE" -gt 5242880 ]; then
                PID=$(pidof mujina-minerd)
                if [ -n "$PID" ]; then
                    kill "$PID"
                fi
            fi
        fi
        if [ -f /sharefs/ipc6.log ]; then
            IPC6_SIZE=$(wc -c /sharefs/ipc6.log 2>/dev/null | awk '{print $1}')
            if [ -n "$IPC6_SIZE" ] && [ "$IPC6_SIZE" -gt 1048576 ]; then
                : > /sharefs/ipc6.log
            fi
        fi
    done
) &

# [6] Hardware stall & IPC recovery watchdog:
# If RTOS detected a genuine stall and flagged /sharefs/reboot_request,
# or if mujina-minerd has been stuck blocked connecting to rtos_core for >=120s,
# execute a full hardware reboot.
#
# GUARDS:
# - Do NOT reboot if Wi-Fi is unprovisioned (user is onboarding via BLE).
# - Do NOT reboot if wlan0 has no IP address yet.
(
    ipc_blocked_counter=0
    while true; do
        sleep 5
        if [ -f /sharefs/reboot_request ]; then
            echo "[watchdog] /sharefs/reboot_request detected -- forcing reboot" >> /data/mujina-minerd.log
            rm -f /sharefs/reboot_request
            sync
            /sbin/reboot -f
        fi

        # Check provisioning state and network connectivity
        ensure_eth0_dhcp
        eth_ip=$(get_iface_ip eth0)
        has_ssid=$(grep -E '^[[:space:]]*ssid=' /data/userconfig/wpa_supplicant.conf 2>/dev/null)
        wlan_ip=$(get_iface_ip wlan0)

        # Only evaluate IPC stall if on eth0 or provisioned and on wlan0
        if [ -n "$eth_ip" ] || { [ -n "$has_ssid" ] && [ -n "$wlan_ip" ]; }; then
            if tail -n 10 /data/mujina-minerd.log 2>/dev/null | grep -q "connecting to rtos_core (blocking)"; then
                ipc_blocked_counter=$((ipc_blocked_counter + 5))
                if [ $ipc_blocked_counter -ge 120 ]; then
                    echo "[watchdog] mujina-minerd stuck blocked connecting to rtos_core for >=120s -- forcing reboot" >> /data/mujina-minerd.log
                    sync
                    /sbin/reboot -f
                fi
            else
                ipc_blocked_counter=0
            fi
        else
            ipc_blocked_counter=0
        fi
    done
) &
