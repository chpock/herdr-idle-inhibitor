//! Native file-lock fixture; never invokes power or Herdr APIs.
fn main() {
    std::fs::write(std::env::args_os().nth(1).unwrap(), b"ready").unwrap();
    std::io::Read::read_exact(&mut std::io::stdin(), &mut [0]).unwrap_or_else(|e| {
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
    });
}
