//! Native file-lock fixture; never invokes power or Herdr APIs.
fn main() {
    use std::io::Write;
    std::io::stdout().write_all(b"ready").unwrap();
    std::io::stdout().flush().unwrap();
    std::io::Read::read_exact(&mut std::io::stdin(), &mut [0]).unwrap_or_else(|e| {
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
    });
}
