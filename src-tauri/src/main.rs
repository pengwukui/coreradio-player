// Windows 下始终不弹出控制台窗口(debug/release 均生效)
#![windows_subsystem = "windows"]

fn main() {
    coreradio_player_lib::run()
}