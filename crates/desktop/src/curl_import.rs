use std::path::Path;

use thandy_api_workbench::{ApiBody, AuthConfig, KeyValue, MultipartField};

pub struct CurlRequest {
    pub method: String,
    pub url: String,
    pub query: Vec<KeyValue>,
    pub headers: Vec<KeyValue>,
    pub auth: AuthConfig,
    pub body: ApiBody,
    pub timeout_ms: u64,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DataMode {
    Form,
    Json,
    UrlEncoded,
    BinaryFile,
}

pub fn parse(command: &str) -> Result<Option<CurlRequest>, String> {
    let command = command.replace("\\\r\n", " ").replace("\\\n", " ");
    let trimmed = command.trim_start();
    let first_word = trimmed.split_whitespace().next().unwrap_or_default();
    let first_word = first_word.rsplit(['/', '\\']).next().unwrap_or(first_word);
    if first_word != "curl" && first_word != "curl.exe" {
        return Ok(None);
    }

    let args = shlex::split(&command).ok_or_else(|| {
        "The cURL command has unmatched quotes or invalid shell escaping.".to_owned()
    })?;
    let Some(command_name) = args.first() else {
        return Err("The cURL command is empty.".to_owned());
    };
    let command_name = command_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command_name);
    if command_name != "curl" && command_name != "curl.exe" {
        return Ok(None);
    }

    let mut url = None;
    let mut method = None;
    let mut head = false;
    let mut get = false;
    let mut upload_path = None;
    let mut put_upload_requested = false;
    let mut headers = Vec::new();
    let mut auth = AuthConfig::None;
    let mut has_auth = false;
    let mut data_mode = None;
    let mut data_values = Vec::new();
    let mut urlencoded_values = Vec::new();
    let mut multipart_fields = Vec::new();
    let mut max_time_ms = None;
    let mut connect_time_ms = None;
    let mut warnings = Vec::new();

    let mut index = 1;
    while index < args.len() {
        let token = args[index].as_str();
        if token == "--" {
            for positional in &args[index + 1..] {
                if url.is_none() {
                    url = Some(positional.clone());
                } else {
                    push_warning(
                        &mut warnings,
                        "Extra positional cURL arguments were ignored.",
                    );
                }
            }
            break;
        }

        let (option, inline_value) = split_option(token);
        match option {
            "--url" => {
                url = Some(option_value(&args, &mut index, inline_value, "--url")?);
            }
            "-X" | "--request" => {
                method = Some(option_value(&args, &mut index, inline_value, option)?);
            }
            "-H" | "--header" => {
                let value = option_value(&args, &mut index, inline_value, option)?;
                add_header(&mut headers, &mut warnings, &value);
            }
            "--proxy-header" => {
                let _ = option_value(&args, &mut index, inline_value, option)?;
                push_warning(
                    &mut warnings,
                    "Proxy-specific headers are not represented in API requests.",
                );
            }
            "-d" | "--data" | "--data-raw" | "--data-ascii" => {
                set_data_mode(&mut data_mode, DataMode::Form, &mut warnings);
                let value = option_value(&args, &mut index, inline_value, option)?;
                if option == "--data" && value.starts_with('@') {
                    push_warning(
                        &mut warnings,
                        "--data @file needs the file contents; the file reference was kept as body text.",
                    );
                }
                data_values.push(value);
            }
            "--data-binary" => {
                let value = option_value(&args, &mut index, inline_value, option)?;
                if let Some(path) = value.strip_prefix('@') {
                    set_data_mode(&mut data_mode, DataMode::BinaryFile, &mut warnings);
                    upload_path = Some(path.to_owned());
                } else {
                    set_data_mode(&mut data_mode, DataMode::Form, &mut warnings);
                    data_values.push(value);
                }
            }
            "--data-urlencode" => {
                set_data_mode(&mut data_mode, DataMode::UrlEncoded, &mut warnings);
                urlencoded_values.push(option_value(&args, &mut index, inline_value, option)?);
            }
            "--json" => {
                set_data_mode(&mut data_mode, DataMode::Json, &mut warnings);
                data_values.push(option_value(&args, &mut index, inline_value, option)?);
                ensure_header(&mut headers, "Accept", "application/json");
                ensure_header(&mut headers, "Content-Type", "application/json");
            }
            "-F" | "--form" | "--form-string" => {
                let raw = option_value(&args, &mut index, inline_value, option)?;
                if let Some(field) =
                    parse_multipart_field(&raw, option == "--form-string", &mut warnings)
                {
                    multipart_fields.push(field);
                }
            }
            "-u" | "--user" => {
                let credentials = option_value(&args, &mut index, inline_value, option)?;
                let (username, password) = credentials
                    .split_once(':')
                    .map_or((credentials.as_str(), ""), |(user, password)| {
                        (user, password)
                    });
                if !credentials.contains(':') {
                    push_warning(
                        &mut warnings,
                        "--user had no password separator; the imported password is empty.",
                    );
                }
                auth = AuthConfig::Basic {
                    username: username.to_owned(),
                    password: password.to_owned(),
                };
                has_auth = true;
            }
            "--oauth2-bearer" => {
                auth = AuthConfig::Bearer {
                    token: option_value(&args, &mut index, inline_value, option)?,
                };
                has_auth = true;
            }
            "-A" | "--user-agent" => {
                let value = option_value(&args, &mut index, inline_value, option)?;
                ensure_header(&mut headers, "User-Agent", &value);
            }
            "-e" | "--referer" => {
                let value = option_value(&args, &mut index, inline_value, option)?;
                ensure_header(&mut headers, "Referer", &value);
            }
            "-b" | "--cookie" => {
                let value = option_value(&args, &mut index, inline_value, option)?;
                ensure_header(&mut headers, "Cookie", &value);
            }
            "--max-time" | "-m" => {
                let value = option_value(&args, &mut index, inline_value, option)?;
                max_time_ms = parse_seconds_ms(&value);
                if max_time_ms.is_none() {
                    push_warning(
                        &mut warnings,
                        "Could not interpret --max-time; the default timeout will be used.",
                    );
                }
            }
            "--connect-timeout" => {
                let value = option_value(&args, &mut index, inline_value, option)?;
                connect_time_ms = parse_seconds_ms(&value);
                if connect_time_ms.is_none() {
                    push_warning(&mut warnings, "Could not interpret --connect-timeout.");
                }
            }
            "-T" | "--upload-file" => {
                upload_path = Some(option_value(&args, &mut index, inline_value, option)?);
                put_upload_requested = true;
            }
            "-G" | "--get" => get = true,
            "-I" | "--head" => head = true,
            "--basic" => {}
            "--digest" | "--ntlm" | "--negotiate" => {
                push_warning(
                    &mut warnings,
                    "Digest, NTLM, and negotiate authentication are not supported by the API request model.",
                );
            }
            "--location"
            | "--location-trusted"
            | "-L"
            | "--compressed"
            | "-s"
            | "--silent"
            | "-S"
            | "--show-error"
            | "-k"
            | "--insecure"
            | "-v"
            | "--verbose"
            | "-f"
            | "--fail"
            | "--fail-with-body"
            | "--globoff"
            | "--path-as-is"
            | "--raw"
            | "-N"
            | "--no-buffer"
            | "--tr-encoding"
            | "--http1.0"
            | "--http1.1"
            | "--http2"
            | "--http2-prior-knowledge"
            | "--http3"
            | "--no-progress-meter"
            | "--progress-bar"
            | "-i"
            | "--include"
            | "-O"
            | "--remote-name"
            | "--remote-header-name" => {
                if option == "--insecure" || option == "-k" {
                    push_warning(
                        &mut warnings,
                        "TLS certificate verification settings are not imported.",
                    );
                }
            }
            "--connect-to" | "--resolve" | "--proxy" | "-x" | "--cacert" | "--cert" | "--key"
            | "--interface" | "--limit-rate" | "--retry" | "--retry-delay" | "--retry-max-time"
            | "--max-redirs" | "--output" | "-o" | "--cookie-jar" | "--netrc-file"
            | "--aws-sigv4" => {
                let _ = option_value(&args, &mut index, inline_value, option)?;
                push_warning(
                    &mut warnings,
                    &format!("{option} is not represented in API requests."),
                );
            }
            "--next" => {
                push_warning(
                    &mut warnings,
                    "Only the first request from a multi-request cURL command was imported.",
                );
            }
            _ if is_short_flag_bundle(token) => {
                if token.contains('k') {
                    push_warning(
                        &mut warnings,
                        "TLS certificate verification settings are not imported.",
                    );
                }
            }
            _ if !token.starts_with('-') => {
                if url.is_none() {
                    url = Some(token.to_owned());
                } else {
                    push_warning(
                        &mut warnings,
                        "Extra positional cURL arguments were ignored.",
                    );
                }
            }
            _ => {
                push_warning(
                    &mut warnings,
                    &format!("Unrecognized cURL option {option} was ignored."),
                );
            }
        }
        index += 1;
    }

    let url = url
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| "No request URL was found in the cURL command.".to_owned())?;
    let timeout_ms = max_time_ms.or(connect_time_ms).unwrap_or(30_000);
    if max_time_ms.is_none() && connect_time_ms.is_some() {
        push_warning(
            &mut warnings,
            "--connect-timeout was mapped to the overall request timeout.",
        );
    } else if max_time_ms.is_some() && connect_time_ms.is_some() {
        push_warning(
            &mut warnings,
            "Only --max-time was imported; connect timeout is not separately configurable.",
        );
    }

    let supplied_content_type = headers
        .iter()
        .rev()
        .find(|header| header.name.eq_ignore_ascii_case("Content-Type"))
        .map(|header| header.value.clone());
    let json_content_type = supplied_content_type
        .as_deref()
        .is_some_and(is_json_content_type);
    let has_payload = !multipart_fields.is_empty()
        || upload_path.is_some()
        || (!get && (!data_values.is_empty() || !urlencoded_values.is_empty()));
    let explicit_content_type = has_payload
        .then(|| take_header(&mut headers, "Content-Type"))
        .flatten();

    let mut query = Vec::new();
    let mut body = ApiBody::None;
    if !multipart_fields.is_empty() {
        if data_mode.is_some() || upload_path.is_some() {
            push_warning(
                &mut warnings,
                "Multiple cURL body modes were present; multipart fields were imported.",
            );
        }
        if explicit_content_type.is_some() {
            push_warning(
                &mut warnings,
                "The explicit multipart Content-Type was replaced so the request engine can add its boundary.",
            );
        }
        body = ApiBody::Multipart {
            fields: multipart_fields,
        };
    } else if let Some(path) = upload_path {
        body = ApiBody::Binary {
            path,
            content_type: explicit_content_type,
        };
    } else if !data_values.is_empty() || !urlencoded_values.is_empty() {
        let raw = data_values.join("&");
        let mode = data_mode.unwrap_or(DataMode::Form);
        if get {
            query = if mode == DataMode::UrlEncoded {
                parse_urlencoded_values(&urlencoded_values, &mut warnings)
            } else {
                parse_form_data(&raw)
            };
        } else {
            body = match mode {
                DataMode::Json => json_or_text(raw, explicit_content_type, true),
                DataMode::UrlEncoded => {
                    let fields = parse_urlencoded_values(&urlencoded_values, &mut warnings);
                    if !fields.is_empty()
                        && explicit_content_type
                            .as_deref()
                            .is_none_or(is_form_content_type)
                    {
                        ApiBody::FormUrlEncoded { fields }
                    } else if let Some(content) =
                        parse_urlencoded_body(&urlencoded_values, &mut warnings)
                    {
                        ApiBody::Text {
                            raw: content,
                            content_type: explicit_content_type
                                .unwrap_or_else(|| "application/x-www-form-urlencoded".to_owned()),
                        }
                    } else {
                        ApiBody::Text {
                            raw: String::new(),
                            content_type: explicit_content_type
                                .unwrap_or_else(|| "application/x-www-form-urlencoded".to_owned()),
                        }
                    }
                }
                DataMode::Form => {
                    if json_content_type {
                        json_or_text(raw, explicit_content_type, false)
                    } else if explicit_content_type.as_deref().is_none_or(|content_type| {
                        content_type
                            .trim()
                            .eq_ignore_ascii_case("application/x-www-form-urlencoded")
                    }) {
                        let fields = parse_form_data(&raw);
                        if fields.is_empty() && !raw.is_empty() {
                            ApiBody::Text {
                                raw,
                                content_type: "application/x-www-form-urlencoded".to_owned(),
                            }
                        } else {
                            ApiBody::FormUrlEncoded { fields }
                        }
                    } else {
                        ApiBody::Text {
                            raw,
                            content_type: explicit_content_type.unwrap_or_default(),
                        }
                    }
                }
                DataMode::BinaryFile => ApiBody::Text {
                    raw,
                    content_type: explicit_content_type
                        .unwrap_or_else(|| "application/x-www-form-urlencoded".to_owned()),
                },
            };
        }
    }

    if !has_auth {
        auth = AuthConfig::None;
    }
    let method = method.unwrap_or_else(|| {
        if head {
            "HEAD".to_owned()
        } else if get {
            "GET".to_owned()
        } else if put_upload_requested {
            "PUT".to_owned()
        } else if !matches!(&body, ApiBody::None) {
            "POST".to_owned()
        } else {
            "GET".to_owned()
        }
    });

    Ok(Some(CurlRequest {
        method,
        url,
        query,
        headers,
        auth,
        body,
        timeout_ms,
        warnings,
    }))
}

fn split_option(token: &str) -> (&str, Option<String>) {
    if token.starts_with("--") {
        if let Some((option, value)) = token.split_once('=') {
            return (option, Some(value.to_owned()));
        }
    } else if token.starts_with('-') {
        for option in ["-X", "-H", "-d", "-F", "-A", "-b", "-e", "-u", "-T", "-m"] {
            if token.starts_with(option) && token.len() > option.len() {
                return (option, Some(token[option.len()..].to_owned()));
            }
        }
    }
    (token, None)
}

fn is_short_flag_bundle(token: &str) -> bool {
    let Some(bundle) = token.strip_prefix('-') else {
        return false;
    };
    bundle.len() > 1
        && bundle
            .chars()
            .all(|flag| matches!(flag, 'L' | 's' | 'S' | 'v' | 'k' | 'i' | 'f' | 'N' | 'O'))
}

fn option_value(
    args: &[String],
    index: &mut usize,
    inline: Option<String>,
    option: &str,
) -> Result<String, String> {
    if let Some(value) = inline {
        return Ok(value);
    }
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{option} requires a value."))
}

fn set_data_mode(mode: &mut Option<DataMode>, next: DataMode, warnings: &mut Vec<String>) {
    if mode.is_some_and(|current| current != next) {
        push_warning(
            warnings,
            "Several cURL body encodings were present; the last body encoding was used.",
        );
    }
    *mode = Some(next);
}

fn add_header(headers: &mut Vec<KeyValue>, warnings: &mut Vec<String>, raw: &str) {
    if raw.starts_with('@') {
        push_warning(
            warnings,
            "Header files referenced with -H @file were not imported.",
        );
        return;
    }
    let Some((name, value)) = raw.split_once(':') else {
        push_warning(warnings, "A cURL header without ':' was ignored.");
        return;
    };
    let name = name.trim();
    if name.is_empty() {
        push_warning(warnings, "A cURL header with an empty name was ignored.");
        return;
    }
    headers.push(KeyValue::new(name, value.trim()));
}

fn ensure_header(headers: &mut Vec<KeyValue>, name: &str, value: &str) {
    if !headers
        .iter()
        .any(|header| header.name.eq_ignore_ascii_case(name))
    {
        headers.push(KeyValue::new(name, value));
    }
}

fn take_header(headers: &mut Vec<KeyValue>, name: &str) -> Option<String> {
    let mut value = None;
    headers.retain(|header| {
        if header.name.eq_ignore_ascii_case(name) {
            value = Some(header.value.clone());
            false
        } else {
            true
        }
    });
    value
}

fn parse_multipart_field(
    raw: &str,
    literal: bool,
    warnings: &mut Vec<String>,
) -> Option<MultipartField> {
    let (name, definition) = raw.split_once('=')?;
    if literal {
        return Some(MultipartField {
            name: name.to_owned(),
            kind: "text".to_owned(),
            value: definition.to_owned(),
            enabled: true,
            filename: None,
            content_type: None,
        });
    }
    let mut segments = definition.split(';');
    let value = segments.next().unwrap_or_default();
    let is_file = !literal && value.starts_with('@');
    let value = if is_file {
        value.trim_start_matches('@').to_owned()
    } else if !literal && value.starts_with('<') {
        push_warning(
            warnings,
            "-F name=<file is not supported; the field was imported as text.",
        );
        value.trim_start_matches('<').to_owned()
    } else {
        value.to_owned()
    };
    let mut filename = if is_file {
        Path::new(&value)
            .file_name()
            .and_then(|filename| filename.to_str())
            .map(str::to_owned)
    } else {
        None
    };
    let mut content_type = None;
    for option in segments {
        if let Some(value) = option.strip_prefix("filename=") {
            filename = Some(value.to_owned());
        } else if let Some(value) = option.strip_prefix("type=") {
            content_type = Some(value.to_owned());
        } else if !option.is_empty() {
            push_warning(
                warnings,
                "An unsupported multipart field option was ignored.",
            );
        }
    }
    Some(MultipartField {
        name: name.to_owned(),
        kind: if is_file { "file" } else { "text" }.to_owned(),
        value,
        enabled: true,
        filename,
        content_type,
    })
}

fn parse_form_data(raw: &str) -> Vec<KeyValue> {
    url::form_urlencoded::parse(raw.as_bytes())
        .map(|(name, value)| KeyValue::new(name, value))
        .collect()
}

fn parse_urlencoded_values(values: &[String], warnings: &mut Vec<String>) -> Vec<KeyValue> {
    values
        .iter()
        .filter_map(|value| {
            if value.starts_with('@') || value.contains('@') && !value.contains('=') {
                push_warning(
                    warnings,
                    "--data-urlencode file references are not supported.",
                );
                return None;
            }
            let Some((name, content)) = value.split_once('=') else {
                push_warning(
                    warnings,
                    "A --data-urlencode value without a field name was ignored.",
                );
                return None;
            };
            Some(KeyValue::new(name, content))
        })
        .collect()
}

fn parse_urlencoded_body(values: &[String], warnings: &mut Vec<String>) -> Option<String> {
    let mut pieces = Vec::new();
    for value in values {
        if value.starts_with('@') || value.contains('@') && !value.contains('=') {
            push_warning(
                warnings,
                "--data-urlencode file references are not supported.",
            );
            continue;
        }
        if let Some((name, content)) = value.split_once('=') {
            let encoded =
                url::form_urlencoded::byte_serialize(content.as_bytes()).collect::<String>();
            pieces.push(format!("{name}={encoded}"));
        }
    }
    (!pieces.is_empty()).then(|| pieces.join("&"))
}

fn json_or_text(raw: String, content_type: Option<String>, forced_json: bool) -> ApiBody {
    if content_type
        .as_deref()
        .is_some_and(|content_type| !is_standard_json_content_type(content_type))
    {
        return ApiBody::Text {
            raw,
            content_type: content_type.unwrap_or_default(),
        };
    }
    if (forced_json || content_type.as_deref().is_some_and(is_json_content_type))
        && serde_json::from_str::<serde_json::Value>(&raw).is_ok()
    {
        ApiBody::Json { raw }
    } else {
        ApiBody::Text {
            raw,
            content_type: content_type.unwrap_or_else(|| "application/json".to_owned()),
        }
    }
}

fn is_json_content_type(value: &str) -> bool {
    let value = value
        .split(';')
        .next()
        .unwrap_or(value)
        .trim()
        .to_ascii_lowercase();
    value == "application/json" || value.ends_with("+json")
}

fn is_standard_json_content_type(value: &str) -> bool {
    value
        .split(';')
        .next()
        .unwrap_or(value)
        .trim()
        .eq_ignore_ascii_case("application/json")
}

fn is_form_content_type(value: &str) -> bool {
    value
        .split(';')
        .next()
        .unwrap_or(value)
        .trim()
        .eq_ignore_ascii_case("application/x-www-form-urlencoded")
}

fn parse_seconds_ms(value: &str) -> Option<u64> {
    let seconds = value.parse::<f64>().ok()?;
    (seconds.is_finite() && seconds > 0.0)
        .then_some((seconds * 1_000.0).round().clamp(1.0, u64::MAX as f64) as u64)
}

fn push_warning(warnings: &mut Vec<String>, warning: &str) {
    if !warnings.iter().any(|existing| existing == warning) {
        warnings.push(warning.to_owned());
    }
}
