fn main() -> Result<(), cameras::capture_process::CaptureProcessError> {
    cameras::capture_process::run_standalone(std::env::args_os())
}
