//! A one-time code among the phone's notifications (an SMS, a bank's push) is handed to Memrium Web, which offers to
//! type it into the page. It goes by a file of the owner's alone in the runtime folder; nothing is logged or kept.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

const WORDS: [&str; 12] = ["code", "код", "otp", "пароль", "password", "passcode", "verification", "verify", "підтвердж", "подтвержд", "3-d secure", "одноразов"];
const MONEY: [&str; 9] = ["грн", "uah", "usd", "eur", "руб", "₴", "$", "€", "zł"];

/// The code a message carries: 4 to 8 digits (or 3 + 3) in one that speaks of a code. Sums of money, card tails,
/// dates and phone numbers are not codes.
pub fn find(text: &str) -> Option<String> {
    let c: Vec<char> = text.to_lowercase().chars().collect();
    let lower: String = c.iter().collect();
    let word = WORDS.iter().filter_map(|w| lower.find(w).map(|at| lower[..at].chars().count())).min()?;
    let digit = |i: usize| c.get(i).is_some_and(char::is_ascii_digit);
    // (what the number is a part of: "12.05", "1 234,50", "+380…", "*4411", "a1234")
    let glued = |i: usize, step: isize| {
        let at = |k: isize| usize::try_from(i as isize + k * step).ok().and_then(|j| c.get(j).copied());
        match at(1) {
            Some('.' | ',' | ':' | '/' | '-') => at(2).is_some_and(|d| d.is_ascii_digit()),
            Some('*' | '•' | '+') => true,
            Some(d) => d.is_ascii_alphabetic(),
            None => false,
        }
    };
    let mut found: Vec<(usize, String)> = Vec::new();
    let mut i = 0;
    while i < c.len() {
        if !digit(i) {
            i += 1;
            continue;
        }
        let start = i;
        while digit(i) {
            i += 1;
        }
        let mut code: String = c[start..i].iter().collect();
        // "123 456" and "123-456"
        if code.len() == 3 && matches!(c.get(i), Some(' ' | '-')) && (1..=3).all(|k| digit(i + k)) && !digit(i + 4) {
            code.extend(&c[i + 1..i + 4]);
            i += 4;
        }
        let after: String = c[i..].iter().take(5).collect();
        let money = MONEY.iter().any(|m| after.trim_start().starts_with(m));
        if (4..=8).contains(&code.len()) && !money && !glued(start, -1) && !glued(i - 1, 1) {
            found.push((start, code));
        }
    }
    // the first after the word; else the nearest before it
    found.iter().find(|f| f.0 > word).or(found.last()).map(|f| f.1.clone())
}

/// Leaves the code for the browser and tells it to look.
pub fn hand_over(code: &str, from: &str) {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from) else { return };
    let file = dir.join("memrium-phone-code");
    let _ = std::fs::remove_file(&file);
    let from: String = from.chars().filter(|c| !c.is_control()).take(40).collect();
    let written = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file).and_then(|mut f| write!(f, "{code}\n{from}\n"));
    if written.is_ok() {
        if let Ok(mut s) = std::os::unix::net::UnixStream::connect(dir.join("memrium-web.sock")) {
            let _ = s.write_all(b"code\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::find;

    #[test]
    fn codes_are_told_from_other_numbers() {
        for (text, code) in [
            ("Your verification code is 482913.", "482913"),
            ("482 913 is your code", "482913"),
            ("Код підтвердження: 0071. Нікому не кажіть", "0071"),
            ("Оплата 1500.00 UAH картка *4411. Пароль 55821", "55821"),
            ("G-731204 is your Google verification code", "731204"),
        ] {
            assert_eq!(find(text).as_deref(), Some(code), "{text}");
        }
        for text in ["Зустрінемось о 1830", "Your code review is at 12:30", "Код знижки діє до 12.12.2026", "Подзвоніть +380441234567, код міста інший", "Списано 2500 грн, пароль не потрібен"] {
            assert_eq!(find(text), None, "{text}");
        }
    }
}
