use super::*;
use smithay::output::{Mode, PhysicalProperties, Subpixel};

fn display(name: &str, x: i32) -> Output {
    let output = Output::new(
        name.into(),
        PhysicalProperties {
            size: (300, 200).into(),
            subpixel: Subpixel::Unknown,
            make: "test".into(),
            model: "test".into(),
            serial_number: String::new(),
        },
    );
    let mode = Mode {
        size: (1920, 1080).into(),
        refresh: 60_000,
    };
    output.change_current_state(Some(mode), None, None, Some((x, 0).into()));
    output
}

/// Keyboard focus took the active output to the second display while the pointer stayed on the first.
#[test]
fn a_surface_that_follows_the_pointer_shows_under_it() {
    let (first, second) = (display("A", 0), display("B", 1920));
    let outputs = [first.clone(), second.clone()];
    let pointer = Some((400., 300.).into());
    assert_eq!(
        agnostic_layer_output(
            LayerFollows::Pointer,
            pointer,
            None,
            outputs.iter(),
            second.clone()
        ),
        first
    );
    let pointer = Some((2500., 300.).into());
    assert_eq!(
        agnostic_layer_output(
            LayerFollows::Pointer,
            pointer,
            None,
            outputs.iter(),
            first.clone()
        ),
        second
    );
}

/// The launcher, dialogs and every surface that did not ask stay where keyboard focus put them.
#[test]
fn any_other_surface_shows_on_the_active_output() {
    let (first, second) = (display("A", 0), display("B", 1920));
    let outputs = [first.clone(), second.clone()];
    let pointer = Some((400., 300.).into());
    assert_eq!(
        agnostic_layer_output(
            LayerFollows::Active,
            pointer,
            None,
            outputs.iter(),
            second.clone()
        ),
        second
    );
}

#[test]
fn without_a_pointer_on_an_output_the_active_output_stands() {
    let (first, second) = (display("A", 0), display("B", 1920));
    let outputs = [first.clone(), second.clone()];
    assert_eq!(
        agnostic_layer_output(
            LayerFollows::Pointer,
            Some((5000., 300.).into()),
            None,
            outputs.iter(),
            second.clone()
        ),
        second
    );
    assert_eq!(
        agnostic_layer_output(
            LayerFollows::Pointer,
            None,
            None,
            outputs.iter(),
            first.clone()
        ),
        first
    );
}

/// The pointer rests on the second display, over another app, while the person types
/// into a window on the first: dictation feedback belongs beside that window.
#[test]
fn a_surface_that_follows_focus_shows_beside_the_focused_window() {
    let (first, second) = (display("A", 0), display("B", 1920));
    let outputs = [first.clone(), second.clone()];
    let pointer = Some((2500., 300.).into());
    assert_eq!(
        agnostic_layer_output(
            LayerFollows::Focus,
            pointer,
            Some(first.clone()),
            outputs.iter(),
            second.clone()
        ),
        first
    );
}

#[test]
fn without_a_focused_window_a_focus_follower_takes_the_active_output() {
    let (first, second) = (display("A", 0), display("B", 1920));
    let outputs = [first.clone(), second.clone()];
    assert_eq!(
        agnostic_layer_output(
            LayerFollows::Focus,
            Some((400., 300.).into()),
            None,
            outputs.iter(),
            second.clone()
        ),
        second
    );
}

fn stream(x: i32) -> Output {
    crate::backend::virtual_output::stream_output_for_tests("VIRTUAL-1", x)
}

/// The streamed game holds the keyboard on its stream output, and the stream shows the game
/// or nothing: dictation feedback or a dialog opens on the screen instead.
#[test]
fn a_surface_that_follows_focus_never_shows_on_a_stream_output() {
    let (screen, stream) = (display("A", 0), stream(1920));
    let outputs = [screen.clone(), stream.clone()];
    assert_eq!(
        agnostic_layer_output(
            LayerFollows::Focus,
            None,
            Some(stream.clone()),
            outputs.iter(),
            screen.clone()
        ),
        screen
    );
}

/// Touch and the pointer of a streamed game land on its stream output, which makes it the
/// active output; a notification or the launcher still opens on the screen.
#[test]
fn a_surface_never_follows_the_pointer_or_the_active_output_onto_a_stream_output() {
    let (screen, stream) = (display("A", 0), stream(1920));
    let outputs = [screen.clone(), stream.clone()];
    let pointer = Some((2500., 300.).into());
    for follows in [LayerFollows::Active, LayerFollows::Pointer] {
        assert_eq!(
            agnostic_layer_output(follows, pointer, None, outputs.iter(), stream.clone()),
            screen
        );
    }
}

/// With only stream outputs left there is no screen for a surface, and it is closed.
#[test]
fn a_stream_output_alone_takes_no_layer_surface() {
    let (screen, stream) = (display("A", 0), stream(1920));
    assert_eq!(
        layer_screen(stream.clone(), [stream.clone(), screen.clone()].iter()),
        Some(screen.clone())
    );
    assert_eq!(
        layer_screen(screen.clone(), [screen.clone()].iter()),
        Some(screen)
    );
    assert_eq!(layer_screen(stream.clone(), [stream].iter()), None);
}
