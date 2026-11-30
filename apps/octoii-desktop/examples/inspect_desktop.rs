#[cfg(all(debug_assertions, target_os = "macos"))]
mod debug {
    use std::{
        env,
        path::{Path, PathBuf},
        time::Duration,
    };

    use octara::{
        App, CaptureSource, CycleReceipt, FrameReceipt, WindowRuntime, prelude::WindowId,
    };
    use octara_devtools::DevtoolsExt;
    use octara_host_native::{ShellError, ShellHook, ShellTraceEvent, ShellTraceStartup};
    use octara_inspect::{
        AgentRequest, InspectHost, Inspector, driver::PaintedCapture, protocol::Capture,
        transport::unix::UnixTransport,
    };

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        env::var_os("OCTOII_DATA_DIR").ok_or("set OCTOII_DATA_DIR to a development profile")?;
        let socket = PathBuf::from(
            env::var_os("OCTARA_INSPECT").ok_or("set OCTARA_INSPECT to a local socket path")?,
        );
        let inspector = DebugInspector {
            transport: UnixTransport::bind(&socket)?,
            inspector: Inspector::default().with_repro_app("octoii_desktop::startup"),
            painted: PaintedCapture::default(),
        };
        let output = socket
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let application = octoii_desktop::startup().with_devtools_output_dir(&socket, output);
        octara_host_native::run_app_with_hook(application, inspector)?;
        Ok(())
    }

    struct DebugInspector {
        transport: UnixTransport,
        inspector: Inspector,
        painted: PaintedCapture,
    }

    impl ShellHook for DebugInspector {
        fn trace_started(&mut self, app: &mut App, startup: ShellTraceStartup<'_>) {
            self.inspector.start_native_repro(app, startup);
        }

        fn trace_mounted(&mut self, app: &mut App) {
            self.inspector.mount_native_repro(app);
        }

        fn trace_enabled(&self) -> bool {
            self.inspector.is_recording_repro()
        }

        fn before_trace(&mut self, app: &App, event: ShellTraceEvent<'_>) {
            self.inspector.record_repro_host_event(app, event);
        }

        fn after_trace(
            &mut self,
            app: &App,
            _: ShellTraceEvent<'_>,
            receipt: Option<&CycleReceipt>,
        ) {
            if let Some(&receipt) = receipt {
                self.inspector.record_repro_cycle(app, receipt);
            }
        }

        fn tick(
            &mut self,
            app: &mut App,
            presented: &dyn Fn(WindowId) -> Option<FrameReceipt>,
        ) -> Result<Option<Duration>, ShellError> {
            let mut host = Observation {
                presented,
                painted: &mut self.painted,
            };
            self.inspector.check_repro_triggers(app, &mut host);
            self.inspector.sample_live_events(app, &host);
            self.transport
                .pump(&mut |request: AgentRequest| self.inspector.execute(app, &mut host, request))
                .map_err(|error| ShellError(error.to_string()))?;
            Ok(Some(Duration::from_millis(20)))
        }
    }

    struct Observation<'a> {
        presented: &'a dyn Fn(WindowId) -> Option<FrameReceipt>,
        painted: &'a mut PaintedCapture,
    }

    impl InspectHost for Observation<'_> {
        fn supports_devtools(&self) -> bool {
            true
        }

        fn presented_frame(&self, window: WindowId) -> Option<u64> {
            (self.presented)(window).map(|frame| frame.stamp.native_rev)
        }

        fn capture(
            &mut self,
            window: &WindowRuntime,
            source: CaptureSource,
            now: Duration,
        ) -> Result<Capture, String> {
            self.painted.capture(window, source, now)
        }
    }
}

#[cfg(all(debug_assertions, target_os = "macos"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    debug::run()
}

#[cfg(not(all(debug_assertions, target_os = "macos")))]
fn main() -> std::process::ExitCode {
    eprintln!("The Octoii Inspector runner requires a debug build on macOS.");
    std::process::ExitCode::FAILURE
}
