//! Replays a streamed reply through the overlay's reply bubble and saves screenshots of it:
//! `OTTOMAN_OVERLAY_VISIBLE=1 cargo run --example reply_preview -- <out dir>`.

use std::time::Duration;

fn main() {
    let dir = std::env::args().nth(1).expect("output directory");
    ottoman::overlay::start();
    std::thread::sleep(Duration::from_millis(500));
    let turns: [&[&str]; 2] = [
        &[
            "I have",
            " filled",
            " out and",
            " submitted",
            " the contact",
            " form",
            " as",
            " requested,",
            " leaving",
            " the message",
            " \"Hello",
            " from",
            " the benchmark.\"",
            " The form",
            " confirmed",
            " that",
            " the message",
            " was sent",
            " successfully.",
        ],
        &[
            "User, it",
            " looks",
            " like that",
            " payment",
            " was declined.",
            " Would",
            " you like",
            " me to",
            " try",
            " again,",
            " or",
            " is",
            " there something",
            " else",
            " I can",
            " help",
            " with?",
        ],
    ];
    let mut shot = 0;
    for turn in turns {
        let mut said = String::new();
        for f in turn {
            said.push_str(f);
            ottoman::overlay::say(&said);
            std::thread::sleep(Duration::from_millis(120));
        }
        for wait in [300, 1500] {
            std::thread::sleep(Duration::from_millis(wait));
            ottoman::desktop::capture_screen().unwrap().save(format!("{dir}/reply-{shot}.png")).unwrap();
            shot += 1;
        }
        ottoman::overlay::turn_over();
    }
    // Leave the last bubble up long enough to look at.
    std::thread::sleep(Duration::from_secs(12));
}
