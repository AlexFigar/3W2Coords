use clap::{Parser, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// Input: a file path, single what3words address, or coordinates (lat,lng)
    #[arg(allow_hyphen_values = true)]
    input: String,

    /// Output file path (optional - defaults to stdout)
    output: Option<String>,

    /// Output format: text, csv, or json
    #[arg(short, long, help = "Output format", default_value = "text")]
    format: OutputFormat,

    /// Perform reverse lookup (coordinates to what3words)
    #[arg(short, long, help = "Coordinate to 3 words (reverse lookup)")]
    reverse: bool,
}

/// Supported output formats for results
#[derive(Debug, Clone, ValueEnum, PartialEq)]
enum OutputFormat {
    Text,
    Csv,
    Json,
}

#[derive(Deserialize, Debug)]
struct ApiResponse {
    coordinates: Coordinates,
}

#[derive(Deserialize, Debug)]
struct ReverseApiResponse {
    words: String,
}

#[derive(Deserialize, Debug)]
struct Coordinates {
    lat: f64,
    lng: f64,
}

/// One lookup result: a what3words address and its coordinates.
#[derive(Serialize, Debug)]
struct Record {
    lat: f64,
    lng: f64,
    words: String,
}

/// Returns None if input is invalid.
fn parse_coordinates(input: &str) -> Option<(f64, f64)> {
    let coords: Vec<&str> = input.split(',').collect();
    if coords.len() == 2 {
        let lat = coords[0].trim().parse::<f64>().ok()?;
        let lng = coords[1].trim().parse::<f64>().ok()?;
        Some((lat, lng))
    } else {
        None
    }
}

/// Words --> Coords: `https://mapapi.what3words.com/api/convert-to-coordinates`
fn lookup_words(client: &Client, words: &str) -> Result<(f64, f64), String> {
    let url = format!(
        "https://mapapi.what3words.com/api/convert-to-coordinates?words={}&format=json",
        words
    );

    let response = client
        .get(&url)
        .header("Accept", "application/json")
        .send()
        .map_err(|e| format!("Request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("API error: {}", response.status()));
    }

    let body = response
        .text()
        .map_err(|e| format!("Failed to read response: {}", e))?;

    if body.contains("\"error\"") {
        return Err("Invalid what3words address".to_string());
    }

    let api_response: ApiResponse =
        serde_json::from_str(&body).map_err(|e| format!("Failed to parse response: {}", e))?;

    Ok((api_response.coordinates.lat, api_response.coordinates.lng))
}

/// Coords --> Words: `https://mapapi.what3words.com/api/convert-to-3wa`
fn reverse_lookup(client: &Client, lat: f64, lng: f64) -> Result<String, String> {
    let url = format!(
        "https://mapapi.what3words.com/api/convert-to-3wa?coordinates={}%2C{}&language=en&format=json",
        lat, lng
    );

    let response = client
        .get(&url)
        .header("Accept", "application/json")
        .send()
        .map_err(|e| format!("Request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("API error: {}", response.status()));
    }

    let body = response
        .text()
        .map_err(|e| format!("Failed to read response: {}", e))?;

    if body.contains("\"error\"") {
        return Err("Invalid coordinates".to_string());
    }

    let api_response: ReverseApiResponse =
        serde_json::from_str(&body).map_err(|e| format!("Failed to parse response: {}", e))?;

    Ok(api_response.words)
}

/// Text/CSV row: `words,lat,lng`
fn record_line(record: &Record) -> String {
    format!("{},{},{}", record.words, record.lat, record.lng)
}

/// Render all records in the requested output format.
/// Text and CSV emit a `words,lat,lng` header followed by one row per record;
/// JSON emits a JSON array of objects (errors never appear in it — they go to stderr).
fn render_output(records: &[Record], format: &OutputFormat) -> String {
    match format {
        OutputFormat::Text | OutputFormat::Csv => {
            let mut lines = vec!["words,lat,lng".to_string()];
            lines.extend(records.iter().map(record_line));
            lines.join("\n")
        }
        OutputFormat::Json => serde_json::to_string(records).expect("records always serialize to JSON"),
    }
}

//Where it begins
fn main() {
    let cli = Cli::parse();
    let client = Client::new();

    // A bare coordinate pair is always a reverse lookup, even without --reverse;
    // for files and single what3words addresses --reverse selects the direction.
    let is_coords = parse_coordinates(&cli.input).is_some();
    let is_file = Path::new(&cli.input).exists();

    // Collect all items to process based on input type
    let (items, reverse): (Vec<String>, bool) = if is_coords {
        // Input is coordinate pair - use reverse lookup mode
        (vec![cli.input.clone()], true)
    } else if is_file {
        // Input is a file - read all items from it (unparseable lines error later per item)
        let input_file = File::open(&cli.input).expect("Failed to open input file");
        let reader = BufReader::new(input_file);
        let items: Vec<String> = reader
            .lines()
            .filter_map(|l| match l {
                Ok(line) => {
                    let line = line.trim().to_string();
                    (!line.is_empty()).then_some(line)
                }
                Err(e) => {
                    eprintln!("Skipping unreadable line: {}", e);
                    None
                }
            })
            .collect();
        (items, cli.reverse)
    } else {
        // Input is a single what3words address
        (vec![cli.input.clone()], cli.reverse)
    };

    // Set up progress bar for bulk operations (more than 1 item)
    let count = items.len();
    let show_progress: bool = count > 1;

    let pb = if show_progress {
        let pb = ProgressBar::new(count as u64);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("{spinner:.green} [{bar:40.cyan/blue}] {pos}/{len}")
                .expect("Invalid progress bar template")
                .progress_chars("#>-"),
        );
        Some(pb)
    } else {
        None
    };

    let mut records: Vec<Record> = Vec::new();
    let mut error_count = 0;

    // Process each item
    for item in items {
        if reverse {
            // Reverse lookup: coordinates -> what3words.
            // Every item must be a lat,lng pair: an unparsable item is reported as an
            // error instead of silently falling back to the CLI input or (0, 0).
            match parse_coordinates(&item) {
                Some((lat, lng)) => match reverse_lookup(&client, lat, lng) {
                    Ok(words) => records.push(Record { lat, lng, words }),
                    Err(e) => {
                        eprintln!("{}: {}", e, item);
                        error_count += 1;
                    }
                },
                None => {
                    eprintln!("Invalid coordinates: {}", item);
                    error_count += 1;
                }
            }
        } else {
            // Forward lookup: what3words -> coordinates
            match lookup_words(&client, &item) {
                Ok((lat, lng)) => records.push(Record { lat, lng, words: item }),
                Err(e) => {
                    eprintln!("{}: {}", e, item);
                    error_count += 1;
                }
            }
        }

        // Update progress bar
        if let Some(ref pb) = pb {
            pb.inc(1);
        }
    }

    // Finish progress bar
    if let Some(pb) = pb {
        pb.finish();
    }

    // Format final output based on requested format
    let output = render_output(&records, &cli.format);

    // Write output to file or stdout
    if let Some(output_path) = &cli.output {
        let mut file = File::create(output_path).expect("Failed to create output file");
        file.write_all(output.as_bytes())
            .expect("Failed to write output");
        file.write_all(b"\n").expect("Failed to write output");
        println!("Output written to {}", output_path);
    } else {
        println!("{}", output);
    }

    // Non-zero exit code when any lookup failed, so scripts can detect partial failures
    if error_count > 0 {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_coordinates, render_output, OutputFormat, Record};

    fn sample_records() -> Vec<Record> {
        vec![Record {
            lat: 48.858358,
            lng: 2.294473,
            words: "prices.slippery.traps".to_string(),
        }]
    }

    #[test]
    fn parses_positive_and_negative_coordinates() {
        assert_eq!(
            parse_coordinates("48.858358,2.294473"),
            Some((48.858358, 2.294473))
        );
        assert_eq!(
            parse_coordinates("-35.018017,138.656941"),
            Some((-35.018017, 138.656941))
        );
        assert_eq!(parse_coordinates(" 51.5 , -0.12 "), Some((51.5, -0.12)));
    }

    #[test]
    fn rejects_input_that_is_not_a_coordinate_pair() {
        // Reverse mode reports these as errors instead of falling back to (0, 0)
        assert_eq!(parse_coordinates("prices.slippery.traps"), None);
        assert_eq!(parse_coordinates("test-words.txt"), None);
        assert_eq!(parse_coordinates("51.5"), None);
        assert_eq!(parse_coordinates("lat,lng"), None);
        assert_eq!(parse_coordinates("51.5,-0.12,extra"), None);
    }

    #[test]
    fn json_output_is_an_array_of_objects() {
        // Regression test: this used to produce an array of escaped JSON strings
        // like ["{\"lat\":...}"] instead of real objects.
        assert_eq!(
            render_output(&sample_records(), &OutputFormat::Json),
            r#"[{"lat":48.858358,"lng":2.294473,"words":"prices.slippery.traps"}]"#
        );
        assert_eq!(render_output(&[], &OutputFormat::Json), "[]");
    }

    #[test]
    fn text_and_csv_output_have_a_header_row() {
        let expected = "words,lat,lng\nprices.slippery.traps,48.858358,2.294473";
        assert_eq!(render_output(&sample_records(), &OutputFormat::Text), expected);
        assert_eq!(render_output(&sample_records(), &OutputFormat::Csv), expected);
        assert_eq!(render_output(&[], &OutputFormat::Text), "words,lat,lng");
    }
}
