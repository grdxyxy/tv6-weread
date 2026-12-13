//! Binary entry for the standalone WeRead client.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tv6_hal::{DeviceHal, HalKind, MockHal};
use tv6_weread::app::{run, write_previews, App};
use tv6_weread::mock::MockServer;
use tv6_weread::store::{default_data_dir, Store};

fn usage() -> &'static str {
    "tv6-weread — 视界 Alpine 独立微信读书客户端\n\
     \n\
     用法:\n\
       tv6-weread [--data-dir DIR] [--mock] [--preview [DIR]]\n\
     \n\
     选项:\n\
       --data-dir DIR   数据与缓存目录（也可设 TV6_WEREAD_HOME）\n\
                        设备上默认 /mnt/onboard/weread，不要写到 /opt\n\
       --mock           启动内置 mock 服务，不登录真实微信账号\n\
       --preview [DIR]  用 mock 走完登录/书架/阅读主路径，写出 PPM 预览图\n\
       -h, --help       显示本说明\n\
     \n\
     环境变量:\n\
       TV6_HAL=device   在设备 framebuffer 上运行\n\
       TV6_HAL=mock     主机预览（默认），帧写到 out/tv6-weread\n\
       TV6_INTERACTIVE  主机 mock 下保持事件循环（需配合输入或 TV6_TAP）\n\
       TV6_WEREAD_HOME  同 --data-dir\n"
}

fn parse_args() -> Result<Opts, String> {
    let mut opts = Opts::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => opts.help = true,
            "--mock" => opts.mock = true,
            "--preview" => {
                opts.preview = true;
                if i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    opts.preview_dir = Some(PathBuf::from(&args[i]));
                }
            }
            "--data-dir" => {
                i += 1;
                let dir = args.get(i).ok_or("--data-dir 需要路径")?;
                opts.data_dir = Some(PathBuf::from(dir));
            }
            other if other.starts_with("--preview=") => {
                opts.preview = true;
                opts.preview_dir = Some(PathBuf::from(&other["--preview=".len()..]));
            }
            other if other.starts_with("--data-dir=") => {
                opts.data_dir = Some(PathBuf::from(&other["--data-dir=".len()..]));
            }
            other => return Err(format!("未知参数: {other}")),
        }
        i += 1;
    }
    Ok(opts)
}

#[derive(Default)]
struct Opts {
    help: bool,
    mock: bool,
    preview: bool,
    preview_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
}

fn open_store(data_dir: &Path, mock_endpoint: Option<String>) -> Result<Store, String> {
    let mut store = Store::open(data_dir).map_err(|e| format!("打开数据目录失败: {e}"))?;
    if let Some(endpoint) = mock_endpoint {
        store.settings.mock_endpoint = Some(endpoint);
        store.save().map_err(|e| format!("写入设置失败: {e}"))?;
    }
    Ok(store)
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("tv6-weread: {err}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<ExitCode, String> {
    let opts = parse_args()?;
    if opts.help {
        print!("{}", usage());
        return Ok(ExitCode::SUCCESS);
    }

    let data_dir = opts.data_dir.unwrap_or_else(default_data_dir);
    if data_dir.starts_with("/opt") {
        return Err("数据目录不能放在 /opt，请使用 /mnt/onboard/weread 或 TV6_WEREAD_HOME".into());
    }

    let mut mock_guard: Option<MockServer> = None;
    let mock_endpoint = if opts.mock || opts.preview {
        let server = MockServer::start().map_err(|e| format!("启动 mock 失败: {e}"))?;
        let endpoint = server.endpoint();
        eprintln!("tv6-weread: mock endpoint {}", endpoint);
        mock_guard = Some(server);
        Some(endpoint)
    } else {
        None
    };

    if opts.preview {
        let out = opts
            .preview_dir
            .unwrap_or_else(|| PathBuf::from("out/tv6-weread"));
        let paths = write_previews(&out, &data_dir, mock_endpoint)
            .map_err(|e| format!("预览失败: {e}"))?;
        for path in paths {
            eprintln!("tv6-weread: wrote {}", path.display());
        }
        let _ = mock_guard;
        return Ok(ExitCode::SUCCESS);
    }

    let store = open_store(&data_dir, mock_endpoint)?;
    eprintln!("tv6-weread: data dir {}", store.data_dir.display());
    let app = App::new(std::sync::Arc::new(std::sync::Mutex::new(store)))
        .map_err(|e| e.to_string())?;

    let code = match HalKind::from_env() {
        HalKind::Mock => {
            let out = PathBuf::from("out/tv6-weread");
            let mut hal = MockHal::new(&out);
            if let Ok(raw) = std::env::var("TV6_TAP") {
                if let Some((x, y)) = parse_xy(&raw) {
                    hal.push_input(tv6_hal::InputEvent::Tap { x, y });
                }
            }
            let interactive = env_flag("TV6_INTERACTIVE");
            if !interactive {
                hal.push_input(tv6_hal::InputEvent::Quit);
            }
            run(app, hal).map_err(|e| e.to_string())?;
            if let Some(path) = last_frame(&out) {
                eprintln!("tv6-weread: wrote {}", path.display());
            }
            ExitCode::SUCCESS
        }
        HalKind::Device => {
            eprintln!("tv6-weread: TV6_HAL=device — opening framebuffer");
            run(app, DeviceHal::vision6()).map_err(|e| e.to_string())?;
            ExitCode::SUCCESS
        }
    };
    let _ = mock_guard;
    Ok(code)
}

fn last_frame(dir: &Path) -> Option<PathBuf> {
    let mut frames: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("ppm"))
        .collect();
    frames.sort();
    frames.pop()
}

fn parse_xy(raw: &str) -> Option<(i32, i32)> {
    let mut parts = raw.split(|c: char| c == ',' || c.is_whitespace());
    let x = parts.next()?.parse().ok()?;
    let y = parts.next()?.parse().ok()?;
    Some((x, y))
}

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}
