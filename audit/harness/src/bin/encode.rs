use nova_server::{encode_request, Request};

fn main() {
    let query = std::env::args().nth(1).expect("query");
    let frame = encode_request(&Request {
        request_id: 1,
        auth_token: None,
        query,
    })
    .unwrap();
    for byte in frame {
        print!("{byte:02x}");
    }
    println!();
}
