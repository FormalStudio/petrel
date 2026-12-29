use std::cell::RefCell;
use std::io::{Read, Write};
use std::process::Stdio;
use std::ptr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use block2::RcBlock;
use objc2::AnyThread;
use objc2::runtime::AnyObject;
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSBitmapImageFileType, NSBitmapImageRep,
    NSDeviceRGBColorSpace, NSGraphicsContext,
};
use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
#[allow(deprecated)]
use objc2_core_location::{CLCircularRegion, CLGeocoder, CLLocationCoordinate2D, CLPlacemark};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSPoint, NSRect, NSSize, NSString};
use objc2_map_kit::{
    MKCoordinateRegion, MKMapSnapshot, MKMapSnapshotOptions, MKMapSnapshotter, MKPointOfInterestFilter,
    MKStandardMapConfiguration,
};
use petrel_proto::Point;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Semaphore;

use super::{Match, Question, View, failed};
use crate::app::Result;

const PATIENCE: Duration = Duration::from_secs(20);
static ASKING: Semaphore = Semaphore::const_new(3);

/// The question goes over standard input: every account of the Mac can read the arguments of a program.
pub async fn ask(question: &Question) -> Result<Vec<u8>> {
    let _turn = ASKING.acquire().await.map_err(|_| failed())?;
    let question = serde_json::to_vec(question).map_err(|_| failed())?;
    let work = async {
        let mut child = Command::new(std::env::current_exe()?)
            .arg("maps")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        if let Some(mut input) = child.stdin.take() {
            input.write_all(&question).await?;
        }
        child.wait_with_output().await
    };
    match tokio::time::timeout(PATIENCE + Duration::from_secs(5), work).await {
        Ok(Ok(output)) if output.status.success() => Ok(output.stdout),
        _ => Err(failed()),
    }
}

pub fn answer() -> anyhow::Result<()> {
    let mut question = Vec::new();
    std::io::stdin().read_to_end(&mut question)?;
    let answer = match serde_json::from_slice(&question).context("this is not a question")? {
        Question::Locate(address) => serde_json::to_vec(&locate(&address)?)?,
        Question::Draw(view) => draw(&view)?,
    };
    Ok(std::io::stdout().write_all(&answer)?)
}

type Slot<T> = Rc<RefCell<Option<T>>>;

/// Lets the answer come in.
fn wait<T>(slot: &Slot<T>) -> anyhow::Result<T> {
    let start = Instant::now();
    while start.elapsed() < PATIENCE {
        // SAFETY: it is a constant.
        CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 0.1, true);
        if let Some(answer) = slot.take() {
            return Ok(answer);
        }
    }
    bail!("there was no answer in time")
}

/// The codes of `kCLErrorDomain` that say that there is no such place.
const NO_PLACE: [isize; 2] = [8, 9];

#[allow(deprecated)]
fn locate(address: &str) -> anyhow::Result<Option<Point>> {
    let slot: Slot<std::result::Result<Option<Match>, isize>> = Rc::default();
    let answered = slot.clone();
    let block = RcBlock::new(move |places: *mut NSArray<CLPlacemark>, error: *mut NSError| {
        // SAFETY: each is an object or null, for as long as this runs.
        let (places, error) = unsafe { (places.as_ref(), error.as_ref()) };
        let found = places.and_then(|places| places.firstObject()).and_then(|place| read(&place));
        *answered.borrow_mut() = Some(match error {
            Some(error) if found.is_none() => Err(error.code()),
            _ => Ok(found),
        });
    });
    // SAFETY: the block is what the method calls once, on this thread.
    let geocoder = unsafe {
        let geocoder = CLGeocoder::new();
        geocoder.geocodeAddressString_completionHandler(&NSString::from_str(address), RcBlock::as_ptr(&block));
        geocoder
    };
    let answer = wait(&slot)?;
    drop(geocoder);
    match answer {
        Ok(found) => Ok(found.and_then(|found| found.certain(address))),
        Err(code) if NO_PLACE.contains(&code) => Ok(None),
        Err(code) => bail!("error {code}"),
    }
}

#[allow(deprecated)]
fn read(place: &CLPlacemark) -> Option<Match> {
    let text = |text: Option<objc2::rc::Retained<NSString>>| text.map(|text| text.to_string());
    // SAFETY: the object stays on this thread.
    unsafe {
        let point = place.location()?.coordinate();
        let region = place.region().and_then(|region| region.downcast::<CLCircularRegion>().ok());
        Some(Match {
            latitude: point.latitude,
            longitude: point.longitude,
            radius: region.map_or(0.0, |region| region.radius()),
            postcode: text(place.postalCode()),
            town: text(place.locality()),
            street: text(place.thoroughfare()),
            number: text(place.subThoroughfare()),
        })
    }
}

fn draw(view: &View) -> anyhow::Result<Vec<u8>> {
    let (width, height, span) = (f64::from(view.width), f64::from(view.height), f64::from(view.span));
    let slot: Slot<Option<Vec<u8>>> = Rc::default();
    let drawn = slot.clone();
    let pixels = (view.width * view.scale, view.height * view.scale);
    let block = RcBlock::new(move |snapshot: *mut MKMapSnapshot, _: *mut NSError| {
        // SAFETY: it is an object or null, for as long as this runs.
        let snapshot = unsafe { snapshot.as_ref() };
        *drawn.borrow_mut() = Some(snapshot.and_then(|snapshot| png(snapshot, pixels)));
    });
    let longest = width.max(height);
    // SAFETY: the objects stay on this thread, and the block is what the method calls once, on this thread.
    let snapshotter = unsafe {
        let options = MKMapSnapshotOptions::new();
        let centre = CLLocationCoordinate2D { latitude: view.latitude, longitude: view.longitude };
        let region = MKCoordinateRegion::with_distance(centre, span * height / longest, span * width / longest);
        options.setRegion(region);
        options.setSize(NSSize::new(width, height));
        let look = if view.dark { NSAppearanceNameDarkAqua } else { NSAppearanceNameAqua };
        options.setAppearance(NSAppearance::appearanceNamed(look).as_deref());
        // Clients draw the person over the middle, where shops would be in the way.
        let map = MKStandardMapConfiguration::new();
        map.setPointOfInterestFilter(Some(&MKPointOfInterestFilter::filterExcludingAllCategories()));
        options.setPreferredConfiguration(&map);
        let snapshotter = MKMapSnapshotter::initWithOptions(MKMapSnapshotter::alloc(), &options);
        snapshotter.startWithCompletionHandler(RcBlock::as_ptr(&block));
        snapshotter
    };
    let picture = wait(&slot)?;
    drop(snapshotter);
    picture.context("there is no map of it")
}

/// The picture is in points, and how many pixels it has depends on the display of the Mac.
fn png(snapshot: &MKMapSnapshot, (width, height): (u32, u32)) -> Option<Vec<u8>> {
    let (wide, high) = (isize::try_from(width).ok()?, isize::try_from(height).ok()?);
    // SAFETY: without planes of its own the bitmap makes them, and the numbers are those of 8 bit RGBA.
    let bitmap = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), ptr::null_mut(), wide, high, 8, 4, true, false, NSDeviceRGBColorSpace, 0, 0,
        )
    }?;
    let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&context));
    let all = NSRect::new(NSPoint::ZERO, NSSize::new(f64::from(width), f64::from(height)));
    // SAFETY: the object stays on this thread.
    unsafe { snapshot.image() }.drawInRect(all);
    NSGraphicsContext::restoreGraphicsState_class();
    // SAFETY: there are no properties.
    let data = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::<_, AnyObject>::new())
    }?;
    Some(data.to_vec())
}
