use std::cell::RefCell;
use std::rc::Rc;

use petrel_proto::{Contact, Point};

use super::fake::{FakeMac, Friend, START, friend};
use super::reader::{Offline, Reader, Trouble};
use super::*;

const HOME: &str = "Calle Inventada, 12, 35001 Las Palmas, Canary Islands";
const WORK: &str = "Avenida de Prueba, 3, 38001 Santa Cruz, Canary Islands";
const THERE: Point = Point { latitude: 28.1, longitude: -15.4, accuracy: 100.0 };

/// What Apple Maps was asked.
type Asked = Rc<RefCell<Vec<String>>>;
type Locate = Box<dyn FnMut(&str) -> Result<Option<Point>, Offline>>;

fn reader(friends: Vec<Friend>) -> (FakeMac, Asked, Reader<FakeMac, Locate>) {
    let (mac, asked) = (FakeMac::new(friends), Asked::default());
    let asks = asked.clone();
    let locate = move |address: &str| {
        asks.borrow_mut().push(address.to_owned());
        if address.contains("offline") { Err(Offline) } else { Ok((address != "Home").then_some(THERE)) }
    };
    (mac.clone(), asked, Reader::new(mac, Box::new(locate)))
}

fn person(name: &str, place: &str, minutes: Millis) -> Person {
    Person { name: name.into(), place: Some(place.into()), at: Some(START - minutes * 60_000), point: Some(THERE) }
}

#[test]
fn everybody_is_read_with_the_whole_address() {
    let (mac, asked, mut reader) =
        reader(vec![friend("Ana Díaz", HOME, 0), friend("Ben", "", 0), friend("Eva", WORK, 4)]);
    let people = reader.look().unwrap();
    assert_eq!(people, [person("Ana Díaz", HOME, 0), Person::named("Ben"), person("Eva", WORK, 4)]);
    assert_eq!(mac.log(), ["start aside", "unfold 0", "open 0", "close", "unfold 2", "open 2", "close"]);
    assert_eq!(*asked.borrow(), [HOME, WORK]);
}

#[test]
fn a_page_is_only_opened_for_a_new_location() {
    let (mac, asked, mut reader) = reader(vec![friend("Ana", HOME, 0), friend("Eva", WORK, 4)]);
    let first = reader.look().unwrap();
    // Once more for the row that folded when the other one was opened.
    reader.look().unwrap();
    mac.log();
    for _ in 0..6 {
        mac.passes(10);
        assert_eq!(reader.look().unwrap(), first);
    }
    assert_eq!(mac.log(), [] as [&str; 0]);
    mac.passes(90);
    mac.state().friends[0].address = WORK.into();
    mac.state().friends[0].at = START + 120_000;
    let moved = &reader.look().unwrap()[0];
    assert_eq!((moved.place.as_deref(), moved.at), (Some(WORK), Some(mac.0.borrow_mut().friends[0].at + 30_000)));
    assert_eq!(asked.borrow().len(), 2);
}

#[test]
fn it_is_started_again_when_it_paused_and_ended_when_nobody_asks() {
    let (mac, _, mut reader) = reader(vec![friend("Ana", HOME, 0)]);
    reader.look().unwrap();
    mac.log();
    mac.passes(200);
    assert!(mac.state().is_paused());
    reader.look().unwrap();
    assert_eq!(mac.log()[..2], ["quit", "start aside"]);
    assert!(!mac.state().is_paused());
    mac.log();
    reader.rest();
    reader.rest();
    assert_eq!(mac.log(), ["quit"]);
}

#[test]
fn whoever_uses_find_my_is_left_alone() {
    let (mac, _, mut reader) = reader(vec![friend("Ana", HOME, 0)]);
    (mac.state().running, mac.state().in_front) = (true, true);
    let people = reader.look().unwrap();
    assert_eq!(people, [Person { place: Some("Canary Islands".into()), point: None, ..person("Ana", "", 0) }]);
    assert_eq!(mac.log(), [] as [&str; 0]);
    mac.state().in_front = false;
    mac.passes(5);
    reader.look().unwrap();
    assert_eq!(mac.log(), [] as [&str; 0]);
    mac.passes(20);
    assert_eq!(reader.look().unwrap(), [person("Ana", HOME, 0)]);
    assert_eq!(mac.log(), ["unfold 0", "open 0", "close"]);
    // It was open before Petrel came.
    reader.rest();
    assert_eq!(mac.log(), [] as [&str; 0]);
}

#[test]
fn somebody_who_turns_to_it_gets_the_window_back() {
    let (mac, _, mut reader) = reader(vec![friend("Ana", HOME, 0)]);
    mac.state().used_at_press = Some(2);
    reader.look().unwrap();
    assert_eq!(mac.log(), ["start aside", "unfold 0", "bring back"]);
    reader.rest();
    assert!(mac.state().running);
}

#[test]
fn the_page_of_somebody_else_is_not_believed() {
    let (mac, asked, mut reader) = reader(vec![friend("Ana", HOME, 0), friend("Eva", WORK, 0)]);
    mac.state().opens = Some(1);
    let people = reader.look().unwrap();
    assert_eq!((people[0].place.as_deref(), people[0].point), (Some("Canary Islands"), None));
    assert!(!asked.borrow().contains(&HOME.to_owned()));
}

#[test]
fn an_address_apple_maps_does_not_know_has_no_point() {
    let (mac, asked, mut reader) = reader(vec![friend("Ana", "Home", 0), friend("Eva", "offline", 0)]);
    let people = reader.look().unwrap();
    assert_eq!((people[0].place.as_deref(), people[0].point), (Some("Home"), None));
    reader.look().unwrap();
    assert_eq!(*asked.borrow(), ["Home", "offline"]);
    mac.passes(40);
    reader.look().unwrap();
    assert_eq!(*asked.borrow(), ["Home", "offline", "offline"]);
}

#[test]
fn it_finds_the_list_from_wherever_it_was() {
    let (mac, _, mut reader) = reader(vec![friend("Ana", HOME, 0)]);
    (mac.state().running, mac.state().tab) = (true, "Devices");
    assert_eq!(reader.look().unwrap().len(), 1);
    assert_eq!(mac.log()[0], "tab People");
    mac.state().page = Some(0);
    reader.look().unwrap();
    assert_eq!(mac.log()[0], "close");
    // Its window was closed: the next look has one of its own.
    mac.state().has_window = false;
    assert_eq!(reader.look(), Err(Trouble::Unreadable));
    assert_eq!(reader.look().unwrap().len(), 1);
    assert_eq!(mac.log(), ["quit", "start aside"]);
}

#[test]
fn the_owner_is_told_what_is_in_the_way() {
    let (mac, _, mut reader) = reader(vec![]);
    assert_eq!(reader.obstacle(), None);
    assert_eq!(reader.look(), Ok(vec![]));
    mac.state().welcome = true;
    assert!(matches!(reader.look(), Err(Trouble::Stuck(_))));
    assert!(reader.obstacle().unwrap().contains("first questions"));
    reader.rest();
    assert_eq!(reader.obstacle(), None);
    mac.state().english = false;
    assert!(reader.obstacle().unwrap().contains("English"));
    mac.state().allowed = false;
    assert!(reader.obstacle().unwrap().contains("System & App Protection Override"));
}

#[test]
fn one_that_an_earlier_petrel_left_behind_is_ended() {
    let mac = FakeMac::new(vec![]);
    (mac.state().running, mac.state().aside) = (true, true);
    let mut reader = Reader::new(mac.clone(), |_: &str| Ok(None));
    reader.rest();
    assert_eq!(mac.log(), ["quit"]);
}

fn card(name: &str, addresses: &[&str]) -> Contact {
    let addresses = addresses.iter().map(|&address| address.to_owned()).collect();
    Contact { id: format!("{name}{addresses:?}"), name: name.into(), addresses, photo: None }
}

#[test]
fn addresses_are_only_told_when_it_is_certain_whose_they_are() {
    let contacts = [
        card("Ana Díaz", &["+34612345678", "ana@example.com"]),
        card("Ana Díaz", &["+34600000001", "+34612345678"]),
        card("Ben", &["+34600000002"]),
        card("Ben", &["+34600000003"]),
    ];
    let mut found = addresses("Ana Díaz", &contacts);
    found.sort();
    assert_eq!(found, ["+34600000001", "+34612345678", "ana@example.com"]);
    for name in ["Ben", "Ana", "Nobody"] {
        assert!(addresses(name, &contacts).is_empty(), "{name}");
    }
    assert_eq!(addresses("+34 612 34 56 78", &contacts), ["+34612345678"]);
    assert_eq!(addresses("Eva@Example.com", &contacts), ["eva@example.com"]);
}

#[test]
fn clients_hear_of_it_when_somebody_moved() {
    let find_my = FindMy::default();
    assert_eq!(find_my.locations(&[]).read_at, None);
    assert!(find_my.set_people(vec![], START, &[]).is_some());
    let contacts = [card("Ana", &["+34612345678"])];
    let ana = person("Ana", HOME, 0);
    let told = find_my.set_people(vec![ana.clone(), Person::named("Ana")], START, &contacts).unwrap();
    // Two people with one name have ids of their own, and nobody knows which one the contact is.
    assert_ne!(told.people[0].id, told.people[1].id);
    assert!(told.people.iter().all(|person| person.addresses.is_empty()));
    let told = find_my.set_people(vec![ana.clone()], START, &contacts).unwrap();
    assert_eq!((told.people[0].addresses.len(), told.people[0].point), (1, Some(THERE)));
    assert_eq!(find_my.set_people(vec![ana], START + 5000, &contacts), None);
    assert_eq!(find_my.locations(&contacts).read_at, Some(START + 5000));
}
