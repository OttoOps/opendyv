//! X11 pointer input sent through XTest under a server grab, so the privacy check reads the
//! windows and the pointer on the same connection, and nothing can map, move or take focus
//! between the check and the input. libxdo sends on its own connection, which would block
//! behind the grab, so enigo takes no part.
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use enigo::{Button, Coordinate};
use opendyv_protocol::{CommandBody, CommandKind};

use super::gate::{GrabCheck, offset};
use super::{
    CoordMode, HeldInput, HeldState, InputGuard, check_x11_i16_coord, parse_click_count, parse_mouse_button,
    resolve_move_target, resolve_point_checked, scroll_pixels_to_ticks,
};
use crate::PlatformError;
use crate::capture::{X11DispatchError, X11InputSnapshot, X11VerifiedPointerAction};
use crate::display::DisplayInfo;
use crate::perfuncted::{X11_LAYOUT_TIMEOUT, X11PointerRequest, live_x11_output};

pub(crate) type Validate<'a> =
    dyn FnMut(&X11InputSnapshot, Option<(i32, i32)>) -> Result<X11VerifiedPointerAction, PlatformError> + 'a;

/// Sends one pointer action on the selected display within the timeout, after `Validate`
/// accepts the layout, windows and pointer read under the grab.
pub(crate) type X11PointerRoute =
    Box<dyn FnMut(&DisplayInfo, Duration, &mut Validate<'_>) -> Result<(), X11DispatchError> + Send>;

pub(crate) fn xtest_route(display: String) -> X11PointerRoute {
    Box::new(move |selected, timeout, validate| {
        crate::capture::x11_dispatch_pointer(
            &display,
            selected.id,
            true,
            true,
            Instant::now() + timeout,
            Arc::new(AtomicBool::new(false)),
            validate,
        )
    })
}

pub(super) fn routes(cmd: &CommandBody) -> bool {
    match cmd.kind {
        CommandKind::Move | CommandKind::Click | CommandKind::Drag | CommandKind::Scroll => true,
        CommandKind::Hold => cmd.button.is_some(),
        _ => false,
    }
}

/// Runs `cmd` through `route`. A refused check sends nothing. A button the grab could not
/// confirm released stays held as uncertain, so later input waits for a release.
pub(super) fn send(
    route: &mut X11PointerRoute,
    display: &DisplayInfo,
    cmd: &CommandBody,
    check: &GrabCheck,
    guard: &dyn InputGuard,
    held: &mut HeldState,
) -> Result<Option<String>, PlatformError> {
    if cmd.kind == CommandKind::Hold {
        return Err(PlatformError::Input(
            "X11 mouse button holds are unavailable while a window rule is active; use a drag".into(),
        ));
    }
    let Some(timeout) = timeout(cmd)? else { return Ok(None) };
    let mut validate = |snapshot: &X11InputSnapshot, pointer: Option<(i32, i32)>| {
        guard.check_cancelled()?;
        check.check(snapshot.windows.as_ref(), pointer)?;
        live_x11_output(snapshot, display, false)?;
        action(display, cmd, pointer)
    };
    match route(display, timeout, &mut validate) {
        Ok(()) => Ok(None),
        Err(X11DispatchError { error, unreleased_button }) => {
            if let Some(button) = unreleased_button.and_then(button_of) {
                held.record_release_uncertain(HeldInput::Button(button));
            }
            Err(error)
        }
    }
}

fn timeout(cmd: &CommandBody) -> Result<Option<Duration>, PlatformError> {
    if cmd.kind != CommandKind::Scroll {
        return Ok(Some(X11_LAYOUT_TIMEOUT));
    }
    let (dy, dx) = (scroll_pixels_to_ticks(cmd.dy)?, scroll_pixels_to_ticks(cmd.dx)?);
    Ok((dy != 0 || dx != 0).then(|| X11PointerRequest::Scroll { dy, dx }.dispatch_timeout()))
}

/// The XTest action for `cmd`, at the points the enigo driver would reach, with `pointer` read
/// under the grab in place of the driver's cursor.
fn action(
    display: &DisplayInfo,
    cmd: &CommandBody,
    pointer: Option<(i32, i32)>,
) -> Result<X11VerifiedPointerAction, PlatformError> {
    let mode = CoordMode::X11I16;
    let current = || pointer.ok_or_else(|| PlatformError::Input("the X11 pointer is not on this screen".into()));
    let bounds = bounds(display)?;
    let (left, top, right, bottom) = bounds;
    let on_display = |(x, y): (i32, i32)| {
        if (left..=right).contains(&x) && (top..=bottom).contains(&y) {
            Ok(())
        } else {
            Err(PlatformError::Input("the X11 pointer is outside the selected display".into()))
        }
    };
    let target = |start: Option<(i32, i32)>| {
        let (x, y, coord) = resolve_move_target(display, cmd, mode)?;
        match coord {
            Coordinate::Abs => Ok((x, y)),
            Coordinate::Rel => offset(start.map_or_else(current, Ok)?, (x, y)),
        }
    };
    let button = || parse_mouse_button(cmd.button.as_deref()).map(button_number);
    Ok(match cmd.kind {
        CommandKind::Move => {
            let (x, y) = xtest_point(target(None)?)?;
            X11VerifiedPointerAction::Move { x, y, verify_destination: cmd.relative == Some(true) }
        }
        CommandKind::Click => {
            let position = if cmd.x.is_some() || cmd.y.is_some() {
                Some(xtest_point(target(None)?)?)
            } else {
                on_display(current()?)?;
                None
            };
            X11VerifiedPointerAction::Click {
                position,
                bounds,
                button: button()?,
                repeat: parse_click_count(cmd.action.as_deref()),
            }
        }
        CommandKind::Drag => {
            let from = match cmd.from {
                Some(from) => resolve_point_checked(display, from.x, from.y, mode)?,
                None => current()?,
            };
            let to = match cmd.to {
                Some(to) => resolve_point_checked(display, to.x, to.y, mode)?,
                None if cmd.x.is_some() || cmd.y.is_some() => target(Some(from))?,
                None => return Err(PlatformError::Input("missing drag destination coordinates".into())),
            };
            let ((from_x, from_y), (to_x, to_y)) = (xtest_point(from)?, xtest_point(to)?);
            X11VerifiedPointerAction::Drag { from_x, from_y, to_x, to_y, button: button()? }
        }
        CommandKind::Scroll => {
            on_display(current()?)?;
            X11VerifiedPointerAction::Scroll {
                bounds,
                dy: scroll_pixels_to_ticks(cmd.dy)?,
                dx: scroll_pixels_to_ticks(cmd.dx)?,
            }
        }
        _ => return Err(PlatformError::Input("not an X11 pointer command".into())),
    })
}

fn xtest_point((x, y): (i32, i32)) -> Result<(i16, i16), PlatformError> {
    check_x11_i16_coord(x, y, true)?;
    Ok((x as i16, y as i16))
}

fn bounds(display: &DisplayInfo) -> Result<(i32, i32, i32, i32), PlatformError> {
    let edge = |origin: i32, extent: u32| {
        i32::try_from(extent).ok().filter(|&extent| extent > 0).and_then(|extent| origin.checked_add(extent - 1))
    };
    let (right, bottom) = edge(display.x, display.width)
        .zip(edge(display.y, display.height))
        .ok_or_else(|| PlatformError::Input("invalid display geometry".into()))?;
    Ok((display.x, display.y, right, bottom))
}

fn button_number(button: Button) -> u8 {
    match button {
        Button::Middle => 2,
        Button::Right => 3,
        _ => 1,
    }
}

fn button_of(number: u8) -> Option<Button> {
    Some(match number {
        1 => Button::Left,
        2 => Button::Middle,
        3 => Button::Right,
        4 => Button::ScrollUp,
        5 => Button::ScrollDown,
        6 => Button::ScrollLeft,
        7 => Button::ScrollRight,
        _ => return None,
    })
}
