# Nano 3S front panel

Build and install fb_button, nano3s_ui and mujina-minerd (nano3s feature) together. The panel uses the existing Linux event2 key. Recovery stays on event0.

| Input | Dashboard | Menu |
| --- | --- | --- |
| Tap | Next page | Next item |
| Double | Quick Select (default Power target) | Previous item |
| Triple | Configurable shortcut (default Toggle night) | Back one level without saving |
| Hold 1.5 seconds and release | Settings | Open or apply |
| Hold 3 seconds and release | Settings | Back |
| Hold 4 seconds and release | System | Back |

The tap window is 290 ms after release. The ring fills during a hold. Release when the desired action appears. Triple-tap or hold for three seconds to go back one level without saving. From confirmation you return to the editor. From an editor you return one level with the same item highlighted. Saving also returns to the menu you opened the editor from. Dashboard shortcuts return directly to the dashboard. After 15 seconds without input, all menus close and pending changes are discarded. Pool changes and pause/resume require a second hold. Tap at the confirmation screen to cancel.

Settings follows the active display theme. The ring shows menu position while browsing and hold progress while pressing. A short low tone at 1.5 seconds signals that you can release to select. A longer low tone signals Back at 3 seconds inside menus or System at 4 seconds on the dashboard. The tones indicate gesture timing. Check the screen for the result of a save. Night mode silences the tones.

The first tap from the IxTech boot splash opens live stats. Single taps cycle through live stats, tuner, best share, network, and the Mujina logo on every theme.

## Quick adjustments

Double-tap from any dashboard page to open Quick Select. By default this opens Power target. Tap to increase or double-tap to decrease. If a target is saved, Clear target appears between MAX and 20 W and requires a second hold to confirm. Hold for 1.5 seconds and release to apply, or triple-tap to discard.

Hold from the dashboard to open Settings with Temp target highlighted. Hold again to edit temperature. In System, choose Double tap or Triple tap. Each shortcut can open Power target, Temp target, Fan preset, Pool preset, LED effect, LED level, Night mode or Auto Tune. Hold to save each selection across restarts. Power target appears in Settings when neither shortcut opens it.

Triple tap defaults to Toggle night, which immediately switches night mode on or off. Choose Night mode instead to review the setting before applying it. Inside menus, triple-tap always goes back one level without saving.

## Controls

- Fan preset offers Auto and Full speed. Auto returns fan control to the automatic controller. Full speed requests 100% manual fan duty until you change it or restart. The panel shows the requested mode, not measured fan RPM.
- Lighting contains LED effect and LED level. Back returns to Lighting and then Settings.
- The green MINING label means the controller link is up and the miner is not reporting idle. A selected tuning profile appears beside it. Check live hashrate and accepted shares separately.

- Power targets are 20, 40, 60, 80, 100, 120 W and MAX. MAX sets the firmware limit of 137 W. Temperature targets range from 30 to 95 C in 5 C steps. Clear target is available for a saved target.
- The editor opens on the closest selectable value and displays the saved value separately. Without a saved target it previews 60 W or 65 C. No change is sent until you hold and release to save.
- Power uses the same Auto Tune target as the dashboard. Choosing a wattage starts a frequency and voltage search, replacing manual power, temperature and hashrate control. MAX requests 137 W. The actual draw can settle below the target under power supply and thermal limits. Target confirmation means the tuner accepted the request. A queued message means acceptance is still unconfirmed.
- Auto Tune shows the current mode. Choose Quiet, Efficient, Balanced or Max hash to enable a profile. Off stops the tuner. Continuous on/off changes the current tuning mode without restarting it. With a custom target, the current target appears as a read-only selection. Power targets are changed via the power editor.
- Temperature is the manual chip temperature throttle, separate from the fan thermostat. Setting it stops Auto Tune, including a power search. Switching back to an Auto Tune target or profile clears the manual temperature target.
- Pool preset uses the dashboard pool order. Choosing a pool requests 100% allocation across restarts, with other pools as backups. The new weights persist like dashboard changes. Saved split restores the previous weights for the same ordered pool identities.
- LED effect and level use the existing LED settings. Auto controls its own brightness. Night mode temporarily suppresses normal LEDs and key beeps. It leaves the display, fan and mining targets alone.
- Best Share follows the tuner page and shows the current miner session's highest difficulty. Restarting the daemon clears it.
- Settings → Best share format changes the main difficulty readout. Compact (default) uses suffixes such as 123M and 1.23G. Scientific shows the same values as 1.2300e+08 and 1.2300e+09. Tap to preview the options, then hold and release to save across restarts. Triple-tap to cancel.

## Panel communication

The renderer reads six lines from /tmp/nano_panel (ring percentage, heading, selection, detail, navigation hint, action). The device adapter owns the commands and units. The miner and button process exchange requests and replies in the owner-only /tmp/mujina-panel directory. The miner starts after Wi-Fi gets an IP address.

## Bench checks

Run `rustc --edition 2021 --test fb_hijack/tests/front_panel.rs -o target/panel_tests` and run the resulting executable. Tests use simulated device responses.

On hardware, check press and release events, ring timing, menu cancellation, screen restoration, status after each queued change, and the dashboard pool split after restoring it. Verify the button and miner processes run as the same user and the firmware emits key-up events.

## Panel connection checks

If the menu shows **Check Wi-Fi**, check the IP screen and Wi-Fi adapter. **Panel not ready** means the miner has not created its request directory. **Panel timeout** means the button service received no matching response. Check the dashboard before retrying a setting since it could have been processed. **Panel permissions** indicates a directory owner or mode mismatch. With shell access, check /tmp/fb_button.log and /data/mujina-minerd.log for panel errors.

Run the transport test on Linux with `rustc --edition 2021 --test fb_hijack/src/panel_link.rs -o /tmp/panel-link-test && /tmp/panel-link-test`.
