use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use google_cloud_documentai_v1::{
    client::DocumentProcessorService,
    model::{BoundingPoly, ProcessRequest, RawDocument},
};
use log::{debug, error, info};
use lopdf::{
    Document, Object, Stream, StringFormat,
    content::{Content, Operation},
    dictionary, xobject,
};
use tokio::sync::Semaphore;

pub const GLYPHLESS_FONT_DATA: &[u8] = include_bytes!("pdf.ttf");

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    #[arg(long, env = "GOOGLE_PROJECT_ID")]
    project_id: String,

    #[arg(long, env = "GOOGLE_LOCATION", default_value = "eu")]
    location: String,

    #[arg(long, env = "DOCAI_PROCESSOR_ID")]
    processor_id: String,

    #[arg(required = true, short, long)]
    output_dir: PathBuf,

    #[arg(required = true, num_args = 1..)]
    input_files: Vec<PathBuf>,
}

struct PdfDimensions {
    width_pt: f32,
    height_pt: f32,
}

#[derive(Debug, Clone)]
struct DocAIBoundingBox {
    x_min: f32,
    y_max: f32,
    width: f32,
    height: f32,
}

impl From<&BoundingPoly> for DocAIBoundingBox {
    fn from(value: &BoundingPoly) -> Self {
        let x_min = value.vertices.iter().map(|v| v.x).min().unwrap_or(0) as f32;
        let x_max = value.vertices.iter().map(|v| v.x).max().unwrap_or(0) as f32;
        let width = x_max - x_min;
        let y_min = value.vertices.iter().map(|v| v.y).min().unwrap_or(0) as f32;
        let y_max = value.vertices.iter().map(|v| v.y).max().unwrap_or(0) as f32;
        let height = y_max - y_min;
        DocAIBoundingBox {
            x_min,
            y_max,
            width,
            height,
        }
    }
}

fn add_glyphless_font(doc: &mut Document) -> Object {
    let font_stream = Stream::new(
        dictionary! { "Length1" => GLYPHLESS_FONT_DATA.len() as i64 },
        GLYPHLESS_FONT_DATA.to_vec(),
    );
    let font_stream_id = doc.add_object(font_stream);

    let font_descriptor = dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => "GlyphLessFont",
        "FontFile2" => font_stream_id,
        "Flags" => 4,
        "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
        "ItalicAngle" => 0,
        "Ascent" => 1000,
        "Descent" => (-200),
        "CapHeight" => 1000,
        "StemV" => 80,
    };
    let descriptor_id = doc.add_object(font_descriptor);

    let cid_font = dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "GlyphLessFont",
        "CIDSystemInfo" => dictionary! {
            "Registry" => "Adobe",
            "Ordering" => "Identity",
            "Supplement" => 0,
        },
        "FontDescriptor" => descriptor_id,
        "DW" => 1000,
        "CIDToGIDMap" => "Identity",
    };
    let cid_font_id = doc.add_object(cid_font);

    let font_dict = dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "GlyphLessFont",
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![cid_font_id.into()],
    };

    doc.add_object(font_dict).into()
}
fn draw_text_in_bounding_box(
    text_to_display: &str,
    font_id_obj: Object,
    bbox: &DocAIBoundingBox,
    pdf_dims: &PdfDimensions,
    operations: &mut Vec<Operation>,
) {
    let font_size = bbox.height;
    let text_length = text_to_display.chars().count() as f32;

    let unscaled_text_width_pt = text_length * font_size;

    let h_scale = if unscaled_text_width_pt > 0.0 {
        (bbox.width / unscaled_text_width_pt) * 100.0
    } else {
        100.0
    };

    operations.push(Operation::new("Tf", vec![font_id_obj, font_size.into()]));
    operations.push(Operation::new("Tz", vec![h_scale.into()]));

    let y_min_pdf_coords = pdf_dims.height_pt - bbox.y_max;
    let y_adjusted = y_min_pdf_coords + (0.2 * bbox.height);

    operations.push(Operation::new(
        "Tm",
        vec![
            1.into(),
            0.into(),
            0.into(),
            1.into(),
            bbox.x_min.into(),
            y_adjusted.into(),
        ],
    ));

    let utf16_bytes: Vec<u8> = text_to_display
        .encode_utf16()
        .flat_map(|c| c.to_be_bytes())
        .collect();

    operations.push(Operation::new(
        "Tj",
        vec![Object::String(utf16_bytes, StringFormat::Hexadecimal)],
    ));
}

async fn process_single_document(
    client: DocumentProcessorService,
    input_path: PathBuf,
    output_path: PathBuf,
    project_id: String,
    location: String,
    processor_id: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let file_name = input_path.file_name().unwrap_or_default().to_string_lossy();
    info!("Starting processing: {file_name}");

    let file_content = std::fs::read(&input_path).map_err(|e| {
        error!("Failed to read file {input_path:?}: {e}");
        e
    })?;

    let name = format!("projects/{project_id}/locations/{location}/processors/{processor_id}");

    let raw_document = RawDocument::new()
        .set_content(file_content)
        .set_mime_type("application/pdf");

    let request = ProcessRequest::new()
        .set_name(name)
        .set_raw_document(raw_document);

    debug!("Sending request to DocumentAI for {file_name}");
    let response = client
        .process_document()
        .with_request(request)
        .send()
        .await
        .map_err(|e| {
            error!("DocumentAI API error for {file_name}: {e}");
            Box::new(e) as Box<dyn std::error::Error + Send + Sync>
        })?;

    let document = response.document.ok_or_else(|| {
        error!("Received empty document from API for {file_name}");
        "No document returned from DocumentAI"
    })?;

    let page = document.pages.first().ok_or("Document has no pages")?;
    let page_image = page.image.as_ref().ok_or("Page has no image")?;

    let pdf_dims = PdfDimensions {
        width_pt: page_image.width as f32,
        height_pt: page_image.height as f32,
    };

    debug!("Reconstructing PDF for {file_name}");
    let image_data_stream = xobject::image_from(page_image.content.to_vec())?;

    let mut doc = Document::with_version("1.5");
    let invisible_font_id = add_glyphless_font(&mut doc);
    let font_name = "InvisibleFont";

    let pages_id = doc.new_object_id();
    let image_xobject_id = doc.add_object(Object::Stream(image_data_stream));
    let image_name = "Im1";

    let mut operations = vec![
        Operation::new("q", vec![]),
        Operation::new(
            "cm",
            vec![
                Object::Real(pdf_dims.width_pt),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(pdf_dims.height_pt),
                Object::Integer(0),
                Object::Integer(0),
            ],
        ),
        Operation::new("Do", vec![Object::Name(image_name.into())]),
        Operation::new("Q", vec![]),
    ];

    operations.push(Operation::new("BT", vec![]));
    operations.push(Operation::new("Tr", vec![3.into()]));

    let font_name_obj = Object::Name(font_name.as_bytes().to_vec());

    let mut token_count = 0;
    for token in &page.tokens {
        if let Some(layout) = &token.layout
            && let Some(text_anchor) = &layout.text_anchor
            && let Some(segment) = text_anchor.text_segments.first()
        {
            let seg_start = segment.start_index as usize;
            let seg_end = segment.end_index as usize;
            if seg_end <= document.text.len() {
                let text = document
                    .text
                    .chars()
                    .skip(seg_start)
                    .take(seg_end - seg_start)
                    .collect::<String>();
                let text = text.trim_end();
                if let Some(bpoly) = &layout.bounding_poly {
                    let bbox: DocAIBoundingBox = bpoly.into();
                    draw_text_in_bounding_box(
                        text,
                        font_name_obj.clone(),
                        &bbox,
                        &pdf_dims,
                        &mut operations,
                    );
                    token_count += 1;
                }
            }
        }
    }
    debug!("Injected {token_count} text tokens into {file_name}");

    operations.push(Operation::new("ET", vec![]));

    let content = Content { operations };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode()?));

    let page_dict = dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => Object::Array(vec![0.into(), 0.into(), pdf_dims.width_pt.into(), pdf_dims.height_pt.into()]),
        "Contents" => content_id,
        "Resources" => dictionary! {
            "Font" => dictionary! {
                font_name => invisible_font_id,
            },
            "XObject" => dictionary! {
                image_name => image_xobject_id,
            },
        },
    };
    let page_id = doc.add_object(page_dict);

    let pages_dict = dictionary! {
        "Type" => "Pages",
        "Kids" => Object::Array(vec![page_id.into()]),
        "Count" => 1,
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages_dict));

    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });

    doc.trailer.set("Root", catalog_id);

    doc.save(&output_path).map_err(|e| {
        error!("Failed to save output PDF to {output_path:?}: {e}");
        e
    })?;

    info!("Successfully saved: {output_path:?}");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    colog::init();

    let args = Args::parse();

    if let Err(e) = std::fs::create_dir_all(&args.output_dir) {
        error!("Could not create output directory: {e}");
        return Err(e.into());
    }

    let endpoint = if args.location == "us" {
        "https://documentai.googleapis.com".to_string()
    } else {
        format!("https://{}-documentai.googleapis.com", args.location)
    };

    info!(
        "Initializing DocumentAI client for location: {}",
        args.location
    );
    let client = DocumentProcessorService::builder()
        .with_endpoint(&endpoint)
        .build()
        .await?;

    let semaphore = Arc::new(Semaphore::new(10));
    let mut tasks = Vec::new();
    let total_files = args.input_files.len();

    info!("Queuing {total_files} files for processing");

    for input_path in args.input_files {
        let client = client.clone();
        let project_id = args.project_id.clone();
        let location = args.location.clone();
        let processor_id = args.processor_id.clone();
        let output_dir = args.output_dir.clone();

        let file_name = input_path
            .file_name()
            .ok_or("Invalid input file path")?
            .to_owned();
        let output_path = output_dir.join(&file_name);

        let semaphore_clone = semaphore.clone();

        let task = tokio::spawn(async move {
            let _permit = match semaphore_clone.acquire_owned().await {
                Ok(p) => p,
                Err(e) => {
                    error!("Semaphore failure: {e}");
                    return;
                }
            };

            if let Err(e) = process_single_document(
                client,
                input_path.clone(),
                output_path,
                project_id,
                location,
                processor_id,
            )
            .await
            {
                error!("Task failed for {input_path:?}: {e}");
            }
        });

        tasks.push(task);
    }

    for task in tasks {
        let _ = task.await;
    }

    info!("All processing tasks completed.");
    Ok(())
}
