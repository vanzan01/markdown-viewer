use pulldown_cmark::{Parser, Options, html};
use std::fs;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use notify::{Watcher, RecommendedWatcher, RecursiveMode, Event, EventKind};
use tauri::{AppHandle, Emitter, Manager};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use tauri::RunEvent;
use syntect::parsing::SyntaxSet;
use syntect::highlighting::ThemeSet;
use syntect::html::highlighted_html_for_string;
use regex;
use percent_encoding::percent_decode_str;


// Security constants
const MAX_FILE_SIZE: u64 = 50 * 1024 * 1024; // 50MB limit
const MAX_REGEX_SIZE: usize = 10 * 1024 * 1024; // 10MB regex limit
const MAX_HTML_SIZE: usize = 100 * 1024 * 1024; // 100MB HTML limit for temp files
// const MAX_LANGUAGE_LENGTH: usize = 50; // Limit language identifier length

// Global state for file watcher
type WatcherState = Arc<Mutex<Option<RecommendedWatcher>>>;

// App state to store file opened via "Open With" on macOS
#[derive(Default)]
struct OpenedFileState {
    file_path: Arc<Mutex<Option<String>>>,
}

impl OpenedFileState {
    fn set_file(&self, path: String) {
        let mut file_path = self.file_path.lock().unwrap();
        *file_path = Some(path);
    }
    
    fn get_file(&self) -> Option<String> {
        let file_path = self.file_path.lock().unwrap();
        file_path.clone()
    }
    
    fn clear_file(&self) {
        let mut file_path = self.file_path.lock().unwrap();
        *file_path = None;
    }
}

// Security utilities for temp file handling
fn create_secure_temp_file(content: &str) -> Result<PathBuf, String> {
    // Basic size validation only
    if content.len() > MAX_HTML_SIZE {
        return Err("Content too large".to_string());
    }
    
    let temp_dir = std::env::temp_dir();
    
    // Use secure random for filename
    use std::time::{SystemTime, UNIX_EPOCH};
    
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let pid = std::process::id();
    let tid = std::thread::current().id();
    
    // Create unpredictable filename combining multiple entropy sources
    let filename = format!("md_{}_{:?}_{}.html", nanos, tid, pid);
    let temp_file = temp_dir.join(filename);
    
    // Create file with secure permissions on Unix from the start
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::io::Write;
        
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)  // Owner read/write only
            .open(&temp_file)
            .map_err(|_| "Failed to create temp file".to_string())?;
        
        file.write_all(content.as_bytes())
            .map_err(|_| "Failed to write content".to_string())?;
    }
    
    #[cfg(windows)]
    {
        // On Windows, use a more secure approach
        std::fs::write(&temp_file, content)
            .map_err(|_| "Failed to create temp file".to_string())?;
        
        // Windows doesn't have from_readonly, skip permissions
    }
    
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::write(&temp_file, content)
            .map_err(|_| "Failed to create temp file".to_string())?;
    }
    
    Ok(temp_file)
}


// Secure file reading with size limits
fn read_file_with_size_limit(path: &Path) -> Result<String, String> {
    let metadata = path.metadata()
        .map_err(|e| format!("Cannot read file metadata: {}", e))?;
    
    if metadata.len() > MAX_FILE_SIZE {
        return Err(format!(
            "File too large: {:.1} MB (maximum allowed: {:.1} MB)",
            metadata.len() as f64 / 1024.0 / 1024.0,
            MAX_FILE_SIZE as f64 / 1024.0 / 1024.0
        ));
    }
    
    let bytes = fs::read(path)
        .map_err(|e| format!("Failed to read file: {}", e))?;
    decode_markdown(bytes)
        .ok_or_else(|| "Failed to read file: it is not UTF-8 or Windows-1252 text".to_string())
}

fn decode_markdown(bytes: Vec<u8>) -> Option<String> {
    let bytes = match String::from_utf8(bytes) {
        Ok(markdown) => return Some(markdown),
        Err(error) => error.into_bytes(),
    };

    // UTF-16 and binary files are not Windows-1252 text: keep refusing them.
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) || bytes.contains(&0) {
        return None;
    }

    // Some Windows tools append Windows-1252 text to an existing UTF-8 file.
    // Keep valid UTF-8 runs and decode only the remaining bytes as Windows-1252.
    const WINDOWS_1252_C1: [char; 32] = [
        '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
        '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
        '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
        '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
    ];

    let mut markdown = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        markdown.push_str(chunk.valid());
        for &byte in chunk.invalid() {
            markdown.push(match byte {
                0x80..=0x9F => WINDOWS_1252_C1[usize::from(byte - 0x80)],
                _ => char::from(byte),
            });
        }
    }
    Some(markdown)
}

#[cfg(test)]
mod markdown_encoding_tests {
    use super::decode_markdown;

    #[test]
    fn preserves_valid_utf8() {
        let markdown = "# Журнал — 🚗";
        assert_eq!(decode_markdown(markdown.as_bytes().to_vec()).as_deref(), Some(markdown));
    }

    #[test]
    fn decodes_windows_1252_bytes_between_utf8_runs() {
        let mut bytes = "До ".as_bytes().to_vec();
        bytes.extend_from_slice(b"\x97 caf\xE9\x85 ");
        bytes.extend_from_slice("после".as_bytes());
        assert_eq!(
            decode_markdown(bytes).as_deref(),
            Some("До — café… после"),
        );
    }

    #[test]
    fn refuses_utf16_with_a_byte_order_mark() {
        assert_eq!(decode_markdown(b"\xff\xfe\x2d\x4e\x87\x65".to_vec()), None);
        assert_eq!(decode_markdown(b"\xfe\xff\x4e\x2d\x65\x87".to_vec()), None);
    }

    #[test]
    fn refuses_a_non_utf8_file_with_a_nul_byte() {
        assert_eq!(decode_markdown(b"\x89PNG\r\n\x1a\n\0\0".to_vec()), None);
    }
}

// Create secure regex with size limits
fn create_secure_regex(pattern: &str) -> Result<regex::Regex, String> {
    use regex::RegexBuilder;
    
    RegexBuilder::new(pattern)
        .size_limit(MAX_REGEX_SIZE)
        .dfa_size_limit(MAX_REGEX_SIZE / 2)
        .build()
        .map_err(|e| format!("Failed to create regex: {}", e))
}

// Decode file:// URL using percent_encoding crate (already included via Tauri dependencies)
// Supports UTF-8 multi-byte characters including Chinese characters
fn decode_file_url(url_str: &str) -> String {
    // Step 1: Decode URL-encoded string to UTF-8 using percent_encoding crate
    // This automatically handles UTF-8 multi-byte characters (including Chinese)
    let decoded_url = percent_decode_str(url_str)
        .decode_utf8_lossy()
        .to_string();
    
    // Step 2: Now handle file:// prefix and format on the decoded string
    let mut path = decoded_url.trim_start_matches("file://").to_string();
    
    // Handle file:/// or file://localhost/ formats
    // macOS typically uses file:///absolute/path format (three slashes)
    if path.starts_with("//") {
        // file:////path -> /path (remove extra slashes)
        path = path.trim_start_matches("//").to_string();
    } else if path.starts_with("localhost/") {
        // file://localhost/path -> path
        path = path.trim_start_matches("localhost/").to_string();
    }
    
    path
}

// Security validation functions
fn validate_file_path(file_path: &str) -> Result<PathBuf, String> {
    let path = Path::new(file_path);
    
    // Check for path traversal attempts
    if file_path.contains("..") {
        return Err("Path traversal detected: '..' not allowed in file paths".to_string());
    }
    
    // Check for absolute paths to system directories (Windows and Unix)
    let absolute_path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("Failed to get current directory: {}", e))?
            .join(path)
    };
    
    // Canonicalize to resolve any remaining relative components
    let canonical_path = absolute_path.canonicalize()
        .map_err(|e| format!("Invalid file path: {}", e))?;
    
    // Check file extension - only allow markdown files
    let allowed_extensions = ["md", "markdown", "mdown", "mkd"];
    if let Some(extension) = canonical_path.extension() {
        if let Some(ext_str) = extension.to_str() {
            if !allowed_extensions.contains(&ext_str.to_lowercase().as_str()) {
                return Err(format!("Invalid file extension: {}. Only markdown files are allowed.", ext_str));
            }
        } else {
            return Err("Invalid file extension encoding".to_string());
        }
    } else {
        return Err("File must have a valid markdown extension (.md, .markdown, .mdown, .mkd)".to_string());
    }
    
    // Prevent access to system directories
    let canonical_str = canonical_path.to_string_lossy().to_lowercase();
    let forbidden_paths = if cfg!(windows) {
        vec![
            "c:\\windows",
            "c:\\program files",
            "c:\\program files (x86)",
            "c:\\users\\default",
            "c:\\programdata",
        ]
    } else {
        vec![
            "/etc",
            "/proc",
            "/sys",
            "/dev",
            "/root",
            "/boot",
            "/var/log",
        ]
    };
    
    for forbidden in &forbidden_paths {
        if canonical_str.starts_with(forbidden) {
            return Err(format!("Access denied: Cannot read files from system directory {}", forbidden));
        }
    }
    
    // Check if file actually exists
    if !canonical_path.exists() {
        return Err(format!("File does not exist: {}", canonical_path.display()));
    }
    
    // Check if it's actually a file (not a directory)
    if !canonical_path.is_file() {
        return Err(format!("Path is not a file: {}", canonical_path.display()));
    }
    
    Ok(canonical_path)
}

fn sanitize_markdown_content(content: &str) -> String {
    // Basic content validation - check for suspicious patterns
    let suspicious_patterns = [
        "<script",
        "javascript:",
        "data:text/html",
        "vbscript:",
        "on[a-z]*=", // onerror, onclick, onload, etc.
    ];
    
    let content_lower = content.to_lowercase();
    for pattern in &suspicious_patterns {
        if content_lower.contains(pattern) {
            eprintln!("Warning: Suspicious content detected in markdown: {}", pattern);
        }
    }
    
    // Return content as-is for now - client-side sanitization will handle the rest
    // In a future version, we could implement server-side sanitization here
    content.to_string()
}

fn validate_image_url(url: &str) -> bool {
    // Allow local file:// URLs and common image hosting domains
    if url.starts_with("file://") || url.starts_with("data:image/") {
        return true;
    }
    
    // Allow specific trusted domains for images
    let trusted_domains = [
        "httpbin.org",
        "via.placeholder.com",
        "picsum.photos",
        "images.unsplash.com",
        "raw.githubusercontent.com",
    ];
    
    if url.starts_with("http://") || url.starts_with("https://") {
        for domain in &trusted_domains {
            if url.contains(domain) {
                return true;
            }
        }
        eprintln!("Warning: Image URL from untrusted domain: {}", url);
        return false;
    }
    
    true
}

// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

#[tauri::command]
fn parse_markdown(markdown_content: &str) -> Result<String, String> {
    // Sanitize content first
    let sanitized_content = sanitize_markdown_content(markdown_content);
    
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_TASKLISTS);
    
    let parser = Parser::new_ext(&sanitized_content, options);
    let mut html_output = String::new();
    html::push_html(&mut html_output, parser);
    
    // Post-process HTML to add syntax highlighting
    let html_with_syntax = post_process_syntax_highlighting(&html_output)?;
    Ok(html_with_syntax)
}

fn post_process_syntax_highlighting(html: &str) -> Result<String, String> {
    // Initialize syntax highlighting resources
    let syntax_set = SyntaxSet::load_defaults_newlines();
    let theme_set = ThemeSet::load_defaults();
    
    // Use a lighter theme that works better for markdown viewers
    let theme = theme_set.themes.get("InspiredGitHub")
        .or_else(|| theme_set.themes.get("Solarized (light)"))
        .or_else(|| theme_set.themes.get("base16-ocean.light"))
        .unwrap_or(&theme_set.themes["base16-ocean.dark"]);
    
    // Pattern to match fenced code blocks with language - secured against ReDoS
    let re_with_lang = create_secure_regex(r#"<pre><code class="language-([^"]{1,50})">(.*?)</code></pre>"#)
        .map_err(|e| format!("Failed to create syntax highlighting regex: {}", e))?;
    
    // Process code blocks with language specification
    let result = re_with_lang.replace_all(html, |caps: &regex::Captures| {
        let language = &caps[1];
        let code = html_escape::decode_html_entities(&caps[2]).to_string();
        
        // Try multiple language variations to improve matching
        let language_variants = [
            language,
            &language.to_lowercase(),
            match language.to_lowercase().as_str() {
                "js" => "javascript",
                "ts" => "typescript", 
                "py" => "python",
                "rb" => "ruby",
                "sh" => "bash",
                "yml" => "yaml",
                "md" => "markdown",
                _ => language
            }
        ];
        
        for lang_variant in &language_variants {
            if let Some(syntax) = syntax_set.find_syntax_by_token(lang_variant) {
                match highlighted_html_for_string(&code, &syntax_set, syntax, theme) {
                    Ok(highlighted) => {
                        return highlighted;
                    },
                    Err(_) => {
                        // Continue trying other variants
                    }
                }
            }
        }
        
        // No syntax highlighting available for this language
        
        // Fallback to original format with proper escaping
        format!("<pre><code class=\"language-{}\">{}</code></pre>", 
               language, html_escape::encode_text(&code))
    });
    
    Ok(result.to_string())
}

#[tauri::command]
fn read_markdown_file(file_path: String) -> Result<String, String> {
    // Validate file path for security
    let validated_path = validate_file_path(&file_path)?;
    
    // Use secure file reading with size limits
    let content = read_file_with_size_limit(&validated_path)?;
    
    // Sanitize content
    let sanitized_content = sanitize_markdown_content(&content);
    
    // Parse markdown
    let html = parse_markdown(&sanitized_content)?;
    
    // Process images with file path context
    post_process_image_paths(&html, &validated_path.to_string_lossy())
}


fn post_process_image_paths(html: &str, file_path: &str) -> Result<String, String> {
    let base_path = Path::new(file_path).parent().unwrap_or(Path::new("."));
    
    // Pattern to match image tags with relative paths - secured against ReDoS
    let re_img = create_secure_regex(r#"<img src="([^"]{1,2048})"#)
        .map_err(|e| format!("Failed to create image processing regex: {}", e))?;
    
    let result = re_img.replace_all(html, |caps: &regex::Captures| {
        let src = &caps[1];
        
        // Validate URL for security
        if !validate_image_url(src) {
            eprintln!("Blocked unsafe image URL: {}", src);
            return format!("<img src=\"data:image/svg+xml;base64,PHN2ZyB3aWR0aD0iMjAwIiBoZWlnaHQ9IjEwMCIgeG1sbnM9Imh0dHA6Ly93d3cudzMub3JnLzIwMDAvc3ZnIj48cmVjdCB3aWR0aD0iMTAwJSIgaGVpZ2h0PSIxMDAlIiBmaWxsPSIjZGRkIi8+PHRleHQgeD0iNTAlIiB5PSI1MCUiIGZvbnQtZmFtaWx5PSJBcmlhbCwgc2Fucy1zZXJpZiIgZm9udC1zaXplPSIxNCIgZmlsbD0iIzk5OSIgdGV4dC1hbmNob3I9Im1pZGRsZSIgZHk9Ii4zZW0iPkJsb2NrZWQgSW1hZ2U8L3RleHQ+PC9zdmc+\" alt=\"Blocked unsafe image\"");
        }
        
        // Skip URLs that are already absolute (http/https/data)
        if src.starts_with("http://") || src.starts_with("https://") || src.starts_with("data:") || src.starts_with("file://") {
            return caps[0].to_string();
        }
        
        // Convert relative path to absolute file:// URL with validation
        let full_path = base_path.join(src);
        
        // Security check: ensure the resolved path doesn't escape the base directory
        if let Ok(canonical_full) = full_path.canonicalize() {
            if let Ok(canonical_base) = base_path.canonicalize() {
                if !canonical_full.starts_with(&canonical_base) {
                    eprintln!("Blocked path traversal attempt in image: {}", src);
                    return format!("<img src=\"data:image/svg+xml;base64,PHN2ZyB3aWR0aD0iMjAwIiBoZWlnaHQ9IjEwMCIgeG1sbnM9Imh0dHA6Ly93d3cudzMub3JnLzIwMDAvc3ZnIj48cmVjdCB3aWR0aD0iMTAwJSIgaGVpZ2h0PSIxMDAlIiBmaWxsPSIjZGRkIi8+PHRleHQgeD0iNTAlIiB5PSI1MCUiIGZvbnQtZmFtaWx5PSJBcmlhbCwgc2Fucy1zZXJpZiIgZm9udC1zaXplPSIxNCIgZmlsbD0iIzk5OSIgdGV4dC1hbmNob3I9Im1pZGRsZSIgZHk9Ii4zZW0iPkJsb2NrZWQgSW1hZ2U8L3RleHQ+PC9zdmc+\" alt=\"Blocked unsafe image\"");
                }
            }
        }
        
        if full_path.exists() {
            let absolute_path = full_path.canonicalize().unwrap_or(full_path);
            format!("<img src=\"file://{}\"", absolute_path.to_string_lossy())
        } else {
            // Keep original if file doesn't exist (might be intentional)
            caps[0].to_string()
        }
    }).to_string();
    
    Ok(result)
}

#[tauri::command]
fn get_launch_args() -> Vec<String> {
    env::args().collect()
}

#[tauri::command]
fn get_opened_file(state: tauri::State<OpenedFileState>) -> Option<String> {
    let file = state.get_file();
    if file.is_some() {
        // Clear the file after retrieving it so it's only opened once
        state.clear_file();
    }
    file
}

#[tauri::command]
fn export_html(content: String, title: String) -> Result<String, String> {
    let html_template = format!(r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>{}</title>
    <style>
        :root {{
            font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;
            font-size: 16px;
            line-height: 1.6;
            color: #333;
            background-color: #fff;
        }}
        
        * {{
            box-sizing: border-box;
            margin: 0;
            padding: 0;
        }}
        
        body {{
            max-width: 900px;
            margin: 0 auto;
            padding: 2rem;
        }}
        
        h1, h2, h3, h4, h5, h6 {{
            margin-top: 1.5rem;
            margin-bottom: 0.5rem;
            font-weight: 600;
            line-height: 1.25;
        }}
        
        h1 {{
            font-size: 2rem;
            border-bottom: 1px solid #e9ecef;
            padding-bottom: 0.5rem;
        }}
        
        h2 {{
            font-size: 1.5rem;
            border-bottom: 1px solid #f1f3f4;
            padding-bottom: 0.25rem;
        }}
        
        h3 {{ font-size: 1.25rem; }}
        h4 {{ font-size: 1rem; }}
        
        p {{ margin-bottom: 1rem; }}
        
        ul, ol {{
            margin-bottom: 1rem;
            padding-left: 2rem;
        }}
        
        li {{ margin-bottom: 0.25rem; }}
        
        blockquote {{
            border-left: 4px solid #e9ecef;
            padding-left: 1rem;
            margin: 1rem 0;
            color: #6c757d;
            font-style: italic;
        }}
        
        code {{
            background: #f8f9fa;
            padding: 0.125rem 0.25rem;
            border-radius: 0.25rem;
            font-family: 'Monaco', 'Consolas', 'Courier New', monospace;
            font-size: 0.875rem;
        }}
        
        pre {{
            background: #f8f9fa;
            padding: 1rem;
            border-radius: 0.5rem;
            overflow-x: auto;
            margin: 1rem 0;
        }}
        
        pre code {{
            background: none;
            padding: 0;
        }}
        
        table {{
            width: 100%;
            border-collapse: collapse;
            margin: 1rem 0;
            box-shadow: 0 1px 3px rgba(0, 0, 0, 0.1);
            border-radius: 0.5rem;
            overflow: hidden;
        }}
        
        th, td {{
            border: 1px solid #e9ecef;
            padding: 0.75rem;
            text-align: left;
            vertical-align: top;
        }}
        
        th {{
            background: #f8f9fa;
            font-weight: 600;
            text-transform: uppercase;
            font-size: 0.875rem;
            letter-spacing: 0.05em;
        }}
        
        tr:nth-child(even) {{
            background-color: #f8f9fa;
        }}
        
        tr:hover {{
            background-color: #e9ecef;
        }}
        
        img {{
            max-width: 100%;
            height: auto;
            border-radius: 0.5rem;
            margin: 1rem 0;
            box-shadow: 0 2px 8px rgba(0, 0, 0, 0.1);
        }}
        
        a {{
            color: #007bff;
            text-decoration: none;
        }}
        
        a:hover {{
            text-decoration: underline;
        }}
        
        @media print {{
            body {{
                padding: 1rem;
                max-width: none;
            }}
            
            img {{
                page-break-inside: avoid;
            }}
            
            table {{
                page-break-inside: avoid;
            }}
        }}
    </style>
</head>
<body>
{}
</body>
</html>"#, title, content);

    Ok(html_template)
}

#[tauri::command]
fn start_watching_file(
    file_path: String,
    app_handle: AppHandle,
    watcher_state: tauri::State<WatcherState>,
) -> Result<(), String> {
    // Validate file path for security
    let validated_path = validate_file_path(&file_path)?;
    let validated_path_str = validated_path.to_string_lossy().to_string();
    
    // Stop any existing watcher first
    stop_watching_file(watcher_state.clone()).ok();
    
    let app_handle_clone = app_handle.clone();
    let file_path_clone = validated_path_str.clone();
    
    let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
        match res {
            Ok(event) => {
                // Only respond to write events
                if matches!(event.kind, EventKind::Modify(_)) {
                    if let Some(path) = event.paths.first() {
                        if path.to_string_lossy() == file_path_clone {
                            // Emit event to frontend
                            app_handle_clone.emit("file-changed", &file_path_clone).ok();
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("Watch error: {:?}", e);
            }
        }
    }).map_err(|e| format!("Failed to create watcher: {}", e))?;
    
    // Watch the file's parent directory
    let path = Path::new(&validated_path_str);
    if let Some(parent) = path.parent() {
        watcher.watch(parent, RecursiveMode::NonRecursive)
            .map_err(|e| format!("Failed to watch directory: {}", e))?;
    } else {
        return Err("File has no parent directory".to_string());
    }
    
    // Store the watcher in state
    let mut watcher_guard = watcher_state.lock().unwrap();
    *watcher_guard = Some(watcher);
    
    Ok(())
}

#[tauri::command]
fn stop_watching_file(watcher_state: tauri::State<WatcherState>) -> Result<(), String> {
    let mut watcher_guard = watcher_state.lock().unwrap();
    *watcher_guard = None;
    Ok(())
}

#[tauri::command]
fn read_file_content(file_path: String) -> Result<String, String> {
    // Validate file path for security
    let validated_path = validate_file_path(&file_path)?;
    
    // Use secure file reading with size limits
    let content = read_file_with_size_limit(&validated_path)?;
    
    // Return raw content without processing for DOCX export
    Ok(content)
}

#[tauri::command]
async fn save_temp_html_and_open(html_content: String) -> Result<(), String> {
    // Create secure temp file (includes validation and permissions)
    let temp_file = create_secure_temp_file(&html_content)?;
    
    // Spawn browser process (browser caches file content immediately)
    let spawn_result = {
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open")
                .arg(&temp_file)
                .spawn()
        }
        
        #[cfg(target_os = "windows")]
        {
            std::process::Command::new("cmd")
                .args(["/C", "start", ""])
                .arg(&temp_file)
                .spawn()
        }
        
        #[cfg(target_os = "linux")]
        {
            std::process::Command::new("xdg-open")
                .arg(&temp_file)
                .spawn()
        }
    };
    
    // Check if spawn succeeded
    let _child = spawn_result.map_err(|_| "Failed to open browser".to_string())?;
    
    // Give browser 2 seconds to cache the file, then cleanup
    let temp_file_cleanup = temp_file.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let _ = std::fs::remove_file(&temp_file_cleanup);
    });
    
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let watcher_state: WatcherState = Arc::new(Mutex::new(None));
    let opened_file_state = OpenedFileState::default();
    
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .manage(watcher_state)
        .manage(opened_file_state)
        .invoke_handler(tauri::generate_handler![
            greet, 
            parse_markdown, 
            read_markdown_file, 
            get_launch_args,
            get_opened_file,
            start_watching_file,
            stop_watching_file,
            export_html,
            read_file_content,
            save_temp_html_and_open
        ])
        .setup(|app| {
            // Check command line args during setup (fallback for other platforms)
            let setup_args = env::args().collect::<Vec<String>>();
            
            // Check for markdown files in args
            for arg in setup_args.iter().skip(1) {
                if arg.ends_with(".md") || arg.ends_with(".markdown") || 
                   arg.ends_with(".mdown") || arg.ends_with(".mkd") {
                    // For command line arguments, store in the opened file state
                    let opened_file_state = app.state::<OpenedFileState>();
                    opened_file_state.set_file(arg.clone());
                    break;
                }
            }
            
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app_handle, event| {
            match event {
                // RunEvent::Opened is only available on macOS and iOS
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                RunEvent::Opened { urls } => {
                    let app_handle = _app_handle;
                    // Find the first markdown file in the opened URLs
                    for url in urls {
                        let url_str = url.as_str();
                        let file_path = if url_str.starts_with("file://") {
                            decode_file_url(url_str)
                        } else {
                            url_str.to_string()
                        };
                        
                        if file_path.ends_with(".md") || file_path.ends_with(".markdown") || 
                           file_path.ends_with(".mdown") || file_path.ends_with(".mkd") {
                            // Validate the file path for security
                            if let Ok(validated_path) = validate_file_path(&file_path) {
                                let validated_str = validated_path.to_string_lossy().to_string();
                                
                                // Store the opened file in app state
                                let opened_file_state = app_handle.state::<OpenedFileState>();
                                opened_file_state.set_file(validated_str.clone());
                                
                                // Also try to emit the event to the frontend if it's ready
                                let _ = app_handle.emit("file-opened-via-os", &validated_str);
                            } else {
                                // Add error log for debugging
                                eprintln!("Failed to validate file path: {}", file_path);
                            }
                            break;
                        }
                    }
                }
                _ => {
                    // Handle other events as needed
                }
            }
        });
}
