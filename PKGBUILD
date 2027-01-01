# Maintainer: Xander Lin <xander-lin@users.noreply.github.com>
# Contributor: screenshot-niri contributors

pkgname=screenshot-niri
pkgver=0.2.4
pkgrel=1
pkgdesc="Wayland screenshot tool with region, screen, niri window, and scrolling capture"
arch=('x86_64' 'aarch64')
url="https://github.com/xander-lin/screenshot-niri"
license=('MIT')
depends=()
makedepends=('cargo' 'git')
conflicts=('screenshot-plain')
source=("screenshot-niri::git+${url}.git#tag=v${pkgver}-niri")
sha256sums=('SKIP')

build() {
    cd "$srcdir/screenshot-niri"
    cargo build --release --locked --bin screenshot
}

check() {
    cd "$srcdir/screenshot-niri"
    cargo test --release --locked
}

package() {
    cd "$srcdir/screenshot-niri"
    install -Dm755 target/release/screenshot "$pkgdir/usr/bin/screenshot"
    install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
    install -Dm644 LICENSE -t "$pkgdir/usr/share/licenses/$pkgname/" 2>/dev/null || true
}
