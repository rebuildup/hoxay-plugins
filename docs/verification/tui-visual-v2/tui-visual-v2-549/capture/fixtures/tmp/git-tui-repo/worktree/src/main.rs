fn alpha() -> i32 {
    let base = 16;
    let bonus = 4;
    base * 2 + bonus
}

fn beta(name: &str) -> String {
    format!("hello {name}")
}

fn gamma(items: &[i32]) -> i32 {
    items.iter().sum()
}

fn delta(flag: bool) -> &'static str {
    if flag {
        "on"
    } else {
        "off"
    }
}

fn epsilon() -> Vec<i32> {
    vec![1, 2, 3, 4, 5]
}

fn zeta() -> i32 {
    43
}

fn eta() -> bool {
    false
}
