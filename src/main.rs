#![windows_subsystem = "windows"]

mod logs;
mod scan;
mod sql;
mod stats;
mod ui;

fn main() {
    ui::run();
}
