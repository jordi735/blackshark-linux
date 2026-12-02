# Desktop controls

Run either command from your regular desktop session after installation. You can omit `~/.local/bin/` if it is on your `PATH`. [Installation](installation.md)

```bash
~/.local/bin/blackshark-gui
~/.local/bin/blackshark-tray
```

In the GUI, **Device** shows connection, battery and charging, and controls ANC and auto-shutoff. **Audio** selects from five EQ presets, and **Mic** adjusts sidetone. The tray shows battery and charging in its menu and tooltip and provides quick access to the same headset settings. The tray needs a panel that supports StatusNotifierItem/AppIndicator icons. Desktop testing includes KDE on Wayland, and the tray screenshot was taken on Cinnamon/X11 with the XApp StatusNotifier bridge.

![Tray menu with battery and headset settings](../assets/tray_icon.png)

## Daemon and autostart

**Daemon unavailable** means the app cannot reach `blacksharkd` on your session bus. **Disconnected** means the daemon is reachable and is waiting for the headset. Both apps reconnect to the daemon after it restarts.

The GUI's **Advanced** tab and the tray's **Daemon** menu show the installed systemd user unit separately. **Start**, **Stop** and **Restart** manage that unit. Use the terminal where you started `blacksharkd` to stop a foreground daemon. The GUI log viewer follows the installed unit's journal.

## Desktop launcher and tray login

Run the relevant command from the source checkout or unpacked release. The first adds **BlackShark Control** to your application menu. The second starts the tray at desktop login.

```bash
install -D -m644 pkg/blackshark-gui.desktop \
  "${XDG_DATA_HOME:-$HOME/.local/share}/applications/blackshark-gui.desktop"
install -D -m644 pkg/blackshark-tray.desktop \
  "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/blackshark-tray.desktop"
```

If your desktop session does not include `~/.local/bin` in its `PATH`, edit `Exec=` in the copied entry to use the full installed path, such as `Exec=/home/alex/.local/bin/blackshark-tray`. Remove the entry you copied to undo the change. Tray autostart is independent of the daemon's login setting. [Daemon autostart](installation.md#answer-the-setup-prompts)

## Experimental game/chat routing

Use PipeWire with its PulseAudio-compatible server (`pipewire-pulse`) and `pactl`. Check for PipeWire in the server name shown by `pactl info`. The headset must appear in `pactl list short sinks` with a sink name containing `blackshark_v3` or `blackshark v3`.

1. In **Advanced → PipeWire Routing (Experimental)**, switch on **Enable**. The GUI creates `blackshark-game` and `blackshark-chat`, both feeding the headset.
2. Start playback in the game and voice app, open **Routing**, then select **Refresh**. Select **Game** or **Chat** beside each app. **Default** moves the selected stream directly to the headset.
3. Use the GUI's **Game / Chat Mix** slider to lower the volume of either virtual sink. At the midpoint both play at full sink volume.

Routing starts disabled each time the GUI opens. Enable routing in one GUI instance at a time because the virtual sinks use fixed names. **Session Rules** lists assignments made in the current GUI session. Assign new streams manually after refreshing. **Remove** clears the listed rule. Use **Default** to move an already-routed stream. If routing stops working, try **Advanced → PipeWire Sinks → Rebuild**. Turn off **Enable** or close the GUI normally to remove its virtual sinks.
