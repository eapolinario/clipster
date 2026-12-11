//! Offline optical character recognition for image clips.
//!
//! On Windows this uses the built-in `Windows.Media.Ocr` engine, which runs
//! entirely on-device — clipboard contents never leave the machine. On other
//! platforms (only used so tests/builds compile) it is a no-op stub.

/// Initialize the calling thread's COM apartment for WinRT activation. Must be
/// called once per thread before any OCR calls; safe to call repeatedly.
#[cfg(windows)]
pub fn init_thread() {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    // Ignore the result: a non-success HRESULT here just means the apartment
    // was already initialized, which is fine for our use.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// Stub for non-Windows builds.
#[cfg(not(windows))]
pub fn init_thread() {}

/// Extract text from an encoded PNG image. Returns `Ok(text)` on success (the
/// text may be empty if the image contains none) and `Err(message)` if OCR is
/// unavailable or fails (e.g. no OCR language pack installed).
#[cfg(windows)]
pub fn recognize_png(png: &[u8]) -> Result<String, String> {
    use windows::Graphics::Imaging::BitmapDecoder;
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

    // Copy the PNG bytes into an in-memory WinRT stream.
    let stream = InMemoryRandomAccessStream::new().map_err(|e| e.to_string())?;
    let writer = DataWriter::CreateDataWriter(&stream).map_err(|e| e.to_string())?;
    writer.WriteBytes(png).map_err(|e| e.to_string())?;
    writer
        .StoreAsync()
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;
    writer
        .FlushAsync()
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;
    // Detach so dropping the writer doesn't close the stream we still need.
    let _ = writer.DetachStream();
    stream.Seek(0).map_err(|e| e.to_string())?;

    // Decode to a SoftwareBitmap the OCR engine can consume.
    let decoder = BitmapDecoder::CreateAsync(&stream)
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;
    let bitmap = decoder
        .GetSoftwareBitmapAsync()
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;

    // Create an engine from the user's languages (None if no OCR pack exists).
    let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|e| e.to_string())?;
    let result = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;

    Ok(result.Text().map_err(|e| e.to_string())?.to_string())
}

/// Stub for non-Windows builds (the app only ships on Windows).
#[cfg(not(windows))]
pub fn recognize_png(_png: &[u8]) -> Result<String, String> {
    Err("OCR is only supported on Windows".to_string())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    // Manual smoke test against a real PNG. Run with:
    //   $env:CLIPSTER_OCR_SAMPLE="C:\path\to\sample.png"
    //   cargo test --lib ocr::tests::recognize_sample -- --ignored --nocapture
    #[test]
    #[ignore]
    fn recognize_sample() {
        let path = std::env::var("CLIPSTER_OCR_SAMPLE").expect("set CLIPSTER_OCR_SAMPLE");
        let bytes = std::fs::read(&path).expect("read sample png");
        init_thread();
        let text = recognize_png(&bytes).expect("ocr should succeed");
        println!("OCR result: {text:?}");
        assert!(!text.trim().is_empty(), "expected non-empty OCR text");
    }
}
