use super::*;

#[test]
fn left_and_right_move_within_the_row_and_enter_picks() {
    let buttons = ['a', 'b', 'c'];
    let mut cursor = 0;
    assert_eq!(button(&mut cursor, &buttons, KeyCode::Left), None);
    assert_eq!(cursor, 0);
    assert_eq!(button(&mut cursor, &buttons, KeyCode::Char('l')), None);
    assert_eq!(cursor, 1);
    button(&mut cursor, &buttons, KeyCode::Right);
    button(&mut cursor, &buttons, KeyCode::Right);
    assert_eq!(cursor, 2);
    assert_eq!(button(&mut cursor, &buttons, KeyCode::Enter), Some('c'));
    assert_eq!(button(&mut cursor, &buttons, KeyCode::Char(' ')), Some('c'));
    // Another key moves and picks nothing.
    assert_eq!(button(&mut cursor, &buttons, KeyCode::Char('x')), None);
    // An empty row has nothing to pick.
    assert_eq!(button::<char>(&mut cursor, &[], KeyCode::Enter), None);
}
