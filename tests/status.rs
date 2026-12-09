use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::Duration;

use machine::status::snapshot;
use serde_json::{Value, json};

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn reads_cpu_memory_disks_gpus_batteries_and_processes_from_proc_and_sys() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let mount = root.join("mnt/data disk");
    fs::create_dir_all(&mount).unwrap();
    write(&root.join("proc/stat"), "cpu  100 0 100 700 100 0 0 0 0 0\ncpu0 50 0 50 350 50 0 0 0 0 0\n");
    write(
        &root.join("proc/cpuinfo"),
        "processor\t: 0\nmodel name\t: AMD Ryzen 9 7950X3D 16-Core Processor\n\nprocessor\t: 1\nmodel name\t: AMD Ryzen 9 7950X3D 16-Core Processor\n",
    );
    write(&root.join("proc/loadavg"), "1.50 0.75 0.25 2/900 12345\n");
    write(
        &root.join("proc/meminfo"),
        "MemTotal:       32768 kB\nMemFree:  1 kB\nMemAvailable:   16384 kB\nSwapTotal:      8192 kB\nSwapFree:       4096 kB\n",
    );
    write(
        &root.join("proc/mounts"),
        &format!(
            "composefs / overlay ro 0 0\n/dev/nvme0n1p3 {} btrfs rw 0 0\n/dev/nvme0n1p3 /var/home btrfs rw 0 0\nproc /proc proc rw 0 0\n",
            mount.display().to_string().replace(' ', "\\040")
        ),
    );
    write(&root.join("proc/sys/kernel/hostname"), "fedora-pc-odesa\n");
    write(&root.join("proc/sys/kernel/osrelease"), "6.17.9-300.fc43.x86_64\n");
    write(&root.join("proc/uptime"), "3600.42 7000.00\n");
    write(
        &root.join("etc/os-release"),
        "NAME=\"Fedora Linux\"\nPRETTY_NAME=\"Fedora Linux 43 (Silverblue)\"\n",
    );
    write(
        &root.join("proc/4242/stat"),
        "4242 (Web Content) S 1 4242 4242 0 -1 4194560 0 0 0 0 30 20 0 0 20 0 1 0 100 1000000 256 18446744073709551615\n",
    );
    write(&root.join("sys/class/hwmon/hwmon0/name"), "acpitz\n");
    write(&root.join("sys/class/hwmon/hwmon0/temp1_input"), "20000\n");
    write(&root.join("sys/class/hwmon/hwmon1/name"), "k10temp\n");
    write(&root.join("sys/class/hwmon/hwmon1/temp1_input"), "54875\n");
    let device = root.join("sys/devices/pci0000:00/0000:03:00.0");
    write(&device.join("vendor"), "0x1002\n");
    write(&device.join("device"), "0x744c\n");
    write(&device.join("gpu_busy_percent"), "37\n");
    write(&device.join("mem_info_vram_used"), "1073741824\n");
    write(&device.join("mem_info_vram_total"), "25753026560\n");
    write(&device.join("hwmon/hwmon5/temp1_input"), "48000\n");
    write(&device.join("hwmon/hwmon5/power1_average"), "61000000\n");
    fs::create_dir_all(root.join("sys/bus/pci/drivers/amdgpu")).unwrap();
    symlink(root.join("sys/bus/pci/drivers/amdgpu"), device.join("driver")).unwrap();
    fs::create_dir_all(root.join("sys/class/drm/card1")).unwrap();
    symlink(&device, root.join("sys/class/drm/card1/device")).unwrap();
    fs::create_dir_all(root.join("sys/class/drm/card1-DP-1")).unwrap();
    symlink(&device, root.join("sys/class/drm/card1-DP-1/device")).unwrap();
    write(&root.join("sys/class/power_supply/AC/type"), "Mains\n");
    write(&root.join("sys/class/power_supply/BAT0/type"), "Battery\n");
    write(&root.join("sys/class/power_supply/BAT0/capacity"), "87\n");
    write(&root.join("sys/class/power_supply/BAT0/status"), "Discharging\n");

    let value: Value = serde_json::to_value(snapshot(root, Duration::ZERO, None).unwrap()).unwrap();

    assert_eq!(
        value["system"],
        json!({"hostname": "fedora-pc-odesa", "os": "Fedora Linux 43 (Silverblue)", "kernel": "6.17.9-300.fc43.x86_64", "uptimeSeconds": 3600})
    );
    assert_eq!(
        value["cpu"],
        json!({"model": "AMD Ryzen 9 7950X3D 16-Core Processor", "threads": 2, "load": [1.5, 0.75, 0.25], "usagePercent": 0.0, "temperatureCelsius": 54.875})
    );
    assert_eq!(
        value["memory"],
        json!({"totalBytes": 33554432, "availableBytes": 16777216, "swapTotalBytes": 8388608, "swapFreeBytes": 4194304})
    );
    let disks = value["disks"].as_array().unwrap();
    assert_eq!(disks.len(), 1);
    assert_eq!(disks[0]["device"], "/dev/nvme0n1p3");
    assert_eq!(disks[0]["mounts"], json!([mount.display().to_string(), "/var/home"]));
    assert!(disks[0]["totalBytes"].as_u64().unwrap() >= disks[0]["availableBytes"].as_u64().unwrap());
    assert_eq!(
        value["gpus"],
        json!([{
            "slot": "0000:03:00.0", "pciId": "1002:744c", "driver": "amdgpu", "name": null, "busyPercent": 37.0,
            "vramUsedBytes": 1073741824u64, "vramTotalBytes": 25753026560u64, "temperatureCelsius": 48.0, "powerWatts": 61.0
        }])
    );
    assert_eq!(value["batteries"], json!([{"name": "BAT0", "capacityPercent": 87, "status": "Discharging"}]));
    assert_eq!(value["topCpu"][0]["pid"], 4242);
    assert_eq!(value["topCpu"][0]["name"], "Web Content");
    assert_eq!(value["topMemory"][0]["memoryBytes"], 256 * rustix::param::page_size() as u64);
    assert_eq!(value["container"], Value::Null);
}
