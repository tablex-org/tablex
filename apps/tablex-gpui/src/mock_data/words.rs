//! The small word lists the generators draw from. Emails use the domains RFC 2606 reserves, so a generated address never
//! belongs to anyone.

pub const FIRST_NAMES: &[&str] = &[
    "Alice", "Bruno", "Chen", "Dana", "Elena", "Farid", "Grace", "Hugo", "Ines", "Jamal", "Kira", "Liam", "Mina", "Noah", "Olga", "Pedro", "Quinn", "Rosa", "Sven", "Tara", "Umar", "Vera", "Wei", "Xavier", "Yara", "Zoe", "Anh", "Binh", "Chi", "Duc",
];
pub const LAST_NAMES: &[&str] = &[
    "Adams", "Brown", "Clark", "Davis", "Evans", "Fischer", "Garcia", "Hughes", "Ito", "Jones", "Kim", "Lopez", "Meyer", "Nguyen", "Okafor", "Patel", "Quist", "Rossi", "Silva", "Tran", "Usman", "Vogel", "Wang", "Xu", "Young", "Zhang",
];
pub const CITIES: &[&str] = &[
    "Amsterdam", "Berlin", "Cairo", "Dublin", "Essen", "Florence", "Geneva", "Hanoi", "Istanbul", "Jakarta", "Kyoto", "Lisbon", "Madrid", "Nairobi", "Oslo", "Prague", "Quito", "Rome", "Seoul", "Tallinn", "Utrecht", "Vienna", "Warsaw", "Zagreb",
];
pub const COUNTRIES: &[&str] = &[
    "Argentina", "Belgium", "Canada", "Denmark", "Egypt", "Finland", "Germany", "Hungary", "India", "Japan", "Kenya", "Latvia", "Mexico", "Norway", "Peru", "Poland", "Spain", "Sweden", "Vietnam", "Zambia",
];
pub const LOREM: &[&str] = &[
    "lorem", "ipsum", "dolor", "sit", "amet", "consectetur", "adipiscing", "elit", "sed", "do", "eiusmod", "tempor", "incididunt", "ut", "labore", "et", "dolore", "magna", "aliqua", "enim", "ad", "minim", "veniam", "quis", "nostrud", "exercitation", "ullamco", "laboris", "nisi", "aliquip", "ex", "ea", "commodo", "consequat",
];
/// The domains of an email address (RFC 2606).
pub const DOMAINS: &[&str] = &["example.com", "example.org", "example.net"];
