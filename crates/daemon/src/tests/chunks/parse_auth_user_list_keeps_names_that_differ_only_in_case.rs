#[test]
fn parse_auth_user_list_keeps_names_that_differ_only_in_case() {
    // upstream: authenticate.c:369 matches names with the case-sensitive
    // wildmatch, so `alice` and `ALICE` are two rules, not one.
    let users = parse_auth_user_list(" alice,BOB, ALICE ,  Carol ");
    let usernames: Vec<&str> = users.iter().map(|u| u.username.as_str()).collect();
    assert_eq!(usernames, ["alice", "BOB", "ALICE", "Carol"]);
}
