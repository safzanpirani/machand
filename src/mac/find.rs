//! Asks the model in models/boxes where the controls in an image are. Runs in the reading process.

use super::cf::Cf;
use super::screen::error_text;
use crate::boxes::{self, Found, SIDE};
use crate::reading::Pixels;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::msg_send;
use std::path::{Path, PathBuf};

/// The compiled model. Core ML loads it only from a folder.
const MODEL: [(&str, &[u8]); 4] = [
    ("coremldata.bin", include_bytes!("../../models/boxes/coremldata.bin")),
    ("metadata.json", include_bytes!("../../models/boxes/metadata.json")),
    ("model.mil", include_bytes!("../../models/boxes/model.mil")),
    ("weights/weight.bin", include_bytes!("../../models/boxes/weights/weight.bin")),
];
/// Another model needs another name here.
const FOLDER: &str = "MacHand/boxes-1.mlmodelc";

#[link(name = "CoreML", kind = "framework")]
unsafe extern "C" {}

/// Puts the model on the disk, once. A process that is ended halfway leaves no half model under that name.
fn folder() -> Result<PathBuf, String> {
    let folder = crate::support().join(FOLDER);
    if folder.is_dir() {
        return Ok(folder);
    }
    let new = folder.with_extension(format!("new-{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        for (name, bytes) in MODEL {
            let file = new.join(name);
            std::fs::create_dir_all(file.parent().unwrap_or(Path::new("/")))?;
            std::fs::write(file, bytes)?;
        }
        std::fs::rename(&new, &folder)
    };
    let written = write();
    if written.is_err() {
        let _ = std::fs::remove_dir_all(&new);
    }
    // Another process may have been quicker.
    if folder.is_dir() { Ok(folder) } else { Err(format!("the model was not written: {written:?}")) }
}

/// The boxes in an image, in its pixels. `scale`: pixels per point.
pub fn boxes(image: Pixels, scale: f64) -> Result<Vec<Found>, String> {
    let folder = folder()?;
    let class = |name: &std::ffi::CStr| AnyClass::get(name).ok_or("this macOS runs no models");
    autoreleasepool(|_| unsafe {
        let mut error: *mut AnyObject = std::ptr::null_mut();
        let text = |s: &str| Cf::string(s);
        let path = text(&folder.to_string_lossy());
        let url: Retained<AnyObject> = msg_send![class(c"NSURL")?, fileURLWithPath: path.raw().cast::<AnyObject>()];
        let config: *mut AnyObject = msg_send![class(c"MLModelConfiguration")?, new];
        let config = Retained::from_raw(config).ok_or("the model takes no settings")?;
        // For the few parts of one window the processor is done before the graphics card has given its first answer.
        // The model counts in 32 bits: in 16 the processor finds fewer controls.
        let _: () = msg_send![&*config, setComputeUnits: 0isize];
        let model: Option<Retained<AnyObject>> = msg_send![class(c"MLModel")?, modelWithContentsOfURL: &*url, configuration: &*config, error: &mut error];
        let model = model.ok_or_else(|| error_text(error))?;

        let shape: Retained<AnyObject> = msg_send![class(c"NSMutableArray")?, array];
        for side in [1, 3, SIDE as isize, SIDE as isize] {
            let number: Retained<AnyObject> = msg_send![class(c"NSNumber")?, numberWithInteger: side];
            let _: () = msg_send![&*shape, addObject: &*number];
        }
        const FLOAT32: isize = 0x10000 | 32;
        let input: *mut AnyObject = msg_send![class(c"MLMultiArray")?, alloc];
        let input: *mut AnyObject = msg_send![input, initWithShape: &*shape, dataType: FLOAT32, error: &mut error];
        let input = Retained::from_raw(input).ok_or_else(|| error_text(error))?;
        let value: Retained<AnyObject> = msg_send![class(c"MLFeatureValue")?, featureValueWithMultiArray: &*input];
        let named: Retained<AnyObject> = msg_send![class(c"NSDictionary")?, dictionaryWithObject: &*value, forKey: text("pixels").raw().cast::<AnyObject>()];
        let given: *mut AnyObject = msg_send![class(c"MLDictionaryFeatureProvider")?, alloc];
        let given: *mut AnyObject = msg_send![given, initWithDictionary: &*named, error: &mut error];
        let given = Retained::from_raw(given).ok_or_else(|| error_text(error))?;

        let mut found = Vec::new();
        for part in boxes::parts(image.width, image.height, scale) {
            let pixels = boxes::given(image, part);
            let to: *mut std::ffi::c_void = msg_send![&*input, dataPointer];
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), to.cast::<f32>(), pixels.len());
            let answer: Option<Retained<AnyObject>> = msg_send![&*model, predictionFromFeatures: &*given, error: &mut error];
            let answer = answer.ok_or_else(|| error_text(error))?;
            let numbers = |name: &str| -> Result<Vec<f32>, String> {
                let value: Option<Retained<AnyObject>> = msg_send![&*answer, featureValueForName: text(name).raw().cast::<AnyObject>()];
                let array: Option<Retained<AnyObject>> = msg_send![&*value.ok_or("the model said nothing")?, multiArrayValue];
                let array = array.ok_or("the model said nothing")?;
                let count: isize = msg_send![&*array, count];
                Ok((0..count).map(|i| {
                    let number: Retained<AnyObject> = msg_send![&*array, objectAtIndexedSubscript: i];
                    msg_send![&*number, floatValue]
                }).collect())
            };
            found.extend(boxes::seen_in(part, (image.width, image.height), &numbers("logits")?, &numbers("boxes")?));
        }
        Ok(boxes::once(found))
    })
}
