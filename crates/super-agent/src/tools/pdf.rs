//! PDFs for `Read`: which pages a call asks for, how many pages a file has,
//! and its pages as images.
//!
//! A PDF is read with two programs of poppler, which must be installed:
//! `pdfinfo` counts the pages and `pdftoppm` draws each page as a JPEG.
//!
//! Rules:
//! - `pages` is one page, `"3"`, or a range, `"1-5"`, counted from 1;
//! - one read returns at most [`MAX_PAGES_PER_READ`] pages;
//! - a read without `pages` returns every page of a PDF with at most
//!   [`MAX_PAGES_WITHOUT_RANGE`] pages; a longer PDF needs `pages`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// The most pages one read returns.
pub const MAX_PAGES_PER_READ: u64 = 20;
/// The most pages a PDF may have to be read without `pages`.
pub const MAX_PAGES_WITHOUT_RANGE: u64 = 10;
/// The dots per inch a page is drawn with.
pub const PAGE_DPI: u32 = 100;
/// The most bytes the pages of one read take together as base64.
pub const MAX_PAGES_BASE64_BYTES: usize = 20 * 1024 * 1024;
/// How long one of the programs may run.
const PROGRAM_TIME_LIMIT: Duration = Duration::from_secs(120);

/// Whether a file that starts with `header` is a PDF.
pub fn is_pdf(header: &[u8]) -> bool {
    header.starts_with(b"%PDF-")
}

/// Pages of a PDF, counted from 1, both ends included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageRange {
    pub first: u64,
    pub last: u64,
}

impl PageRange {
    /// How many pages the range has.
    pub fn count(&self) -> u64 {
        self.last - self.first + 1
    }
}

/// The pages a `pages` argument asks for: `"3"` or `"1-5"`, at most
/// [`MAX_PAGES_PER_READ`] of them.
pub fn parse_pages(pages: &str) -> anyhow::Result<PageRange> {
    let number = |text: &str| {
        let text = text.trim();
        (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse::<u64>().ok())
            .flatten()
            .filter(|page| *page >= 1)
    };
    let range = match pages.split_once('-') {
        Some((first, last)) => number(first).zip(number(last)),
        None => number(pages).map(|page| (page, page)),
    };
    let Some((first, last)) = range.filter(|(first, last)| first <= last) else {
        anyhow::bail!(
            "pages must be one page or a range of pages counted from 1, such as \"3\" or \"1-5\", and \"{pages}\" is neither; give it in that form."
        );
    };
    let range = PageRange { first, last };
    if range.count() > MAX_PAGES_PER_READ {
        anyhow::bail!(
            "pages \"{pages}\" asks for {} pages, and one read returns at most {MAX_PAGES_PER_READ}; ask for fewer pages.",
            range.count()
        );
    }
    Ok(range)
}

/// The pages a read of a PDF with `total` pages returns: those `asked` for,
/// as far as the PDF has them, or all of them when none were asked for and
/// the PDF is short enough.
pub fn pages_to_read(
    path: &Path,
    total: u64,
    asked: Option<PageRange>,
) -> anyhow::Result<PageRange> {
    if total == 0 {
        anyhow::bail!("The PDF {} has no pages to read.", path.display());
    }
    match asked {
        Some(asked) if asked.first > total => anyhow::bail!(
            "The PDF {} has {total} pages, so it has no page {}; ask for pages up to {total}.",
            path.display(),
            asked.first
        ),
        Some(asked) => Ok(PageRange {
            first: asked.first,
            last: asked.last.min(total),
        }),
        None if total > MAX_PAGES_WITHOUT_RANGE => anyhow::bail!(
            "The PDF {} has {total} pages, more than the {MAX_PAGES_WITHOUT_RANGE} a read without pages returns; ask for a range with pages, such as \"1-5\", at most {MAX_PAGES_PER_READ} pages a read.",
            path.display()
        ),
        None => Ok(PageRange {
            first: 1,
            last: total,
        }),
    }
}

/// The two programs of poppler that read a PDF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfPrograms {
    /// Prints what a PDF is, its number of pages among it.
    pub pdfinfo: PathBuf,
    /// Draws the pages of a PDF as images.
    pub pdftoppm: PathBuf,
}

impl Default for PdfPrograms {
    /// The programs by their names, found on the `PATH`.
    fn default() -> Self {
        PdfPrograms {
            pdfinfo: "pdfinfo".into(),
            pdftoppm: "pdftoppm".into(),
        }
    }
}

impl PdfPrograms {
    /// How many pages the PDF at `path` has.
    pub async fn page_count(&self, path: &Path, cancel: &CancellationToken) -> anyhow::Result<u64> {
        let mut command = Command::new(&self.pdfinfo);
        command.arg(path);
        let output = run(command, &self.pdfinfo, path, cancel).await?;
        String::from_utf8_lossy(&output)
            .lines()
            .find_map(|line| line.strip_prefix("Pages:"))
            .and_then(|count| count.trim().parse().ok())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Could not read the PDF {}: {} did not say how many pages it has.",
                    path.display(),
                    self.pdfinfo.display()
                )
            })
    }

    /// The pages `range` of the PDF at `path` as JPEG images, in their
    /// order.
    pub async fn draw(
        &self,
        path: &Path,
        range: PageRange,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        let folder = tempfile::Builder::new()
            .prefix("super-pdf-")
            .tempdir()
            .map_err(|error| anyhow::anyhow!("Could not create a temporary folder: {error}."))?;
        let mut command = Command::new(&self.pdftoppm);
        command
            .arg("-jpeg")
            .args(["-r", &PAGE_DPI.to_string()])
            .args(["-f", &range.first.to_string()])
            .args(["-l", &range.last.to_string()])
            .arg(path)
            .arg(folder.path().join("page"));
        run(command, &self.pdftoppm, path, cancel).await?;

        // The program names each image after its page, `page-07.jpg`, with
        // as many digits as the PDF's last page has.
        let mut drawn: Vec<(u64, PathBuf)> = std::fs::read_dir(folder.path())
            .map_err(|error| anyhow::anyhow!("Could not read {}: {error}.", path.display()))?
            .filter_map(|entry| {
                let file = entry.ok()?.path();
                let page = file
                    .file_stem()?
                    .to_str()?
                    .rsplit_once('-')?
                    .1
                    .parse()
                    .ok()?;
                Some((page, file))
            })
            .collect();
        drawn.sort();
        let mut images = Vec::with_capacity(drawn.len());
        for (_, file) in drawn {
            images.push(
                tokio::fs::read(&file).await.map_err(|error| {
                    anyhow::anyhow!("Could not read {}: {error}.", path.display())
                })?,
            );
        }
        if images.len() as u64 != range.count() {
            anyhow::bail!(
                "Could not read the PDF {}: {} drew {} of the {} pages asked for.",
                path.display(),
                self.pdftoppm.display(),
                images.len(),
                range.count()
            );
        }
        Ok(images)
    }
}

/// Run `command`, the poppler program `program`, on the PDF at `path` and
/// return what it printed. A program that is not installed, fails, takes
/// too long or is cancelled is an error.
async fn run(
    mut command: Command,
    program: &Path,
    path: &Path,
    cancel: &CancellationToken,
) -> anyhow::Result<Vec<u8>> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "Reading a PDF needs the programs pdfinfo and pdftoppm of poppler, and {} was not found; install poppler (the package poppler-utils on Linux, poppler with Homebrew on macOS), or read the PDF with another program through Bash.",
                program.display()
            )
        } else {
            anyhow::anyhow!("Could not start {}: {error}.", program.display())
        }
    })?;
    let output = tokio::select! {
        output = child.wait_with_output() => output
            .map_err(|error| anyhow::anyhow!("Could not run {}: {error}.", program.display()))?,
        _ = cancel.cancelled() => anyhow::bail!("Read cancelled"),
        _ = tokio::time::sleep(PROGRAM_TIME_LIMIT) => anyhow::bail!(
            "Could not read the PDF {}: {} did not finish within {} seconds; ask for fewer pages.",
            path.display(),
            program.display(),
            PROGRAM_TIME_LIMIT.as_secs()
        ),
    };
    if !output.status.success() {
        let errors = String::from_utf8_lossy(&output.stderr);
        let reason = errors
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("it gave no reason");
        anyhow::bail!(
            "Could not read the PDF {}: {} failed: {reason}",
            path.display(),
            program.display()
        );
    }
    Ok(output.stdout)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A PDF with `pages` empty pages, each 200 points wide and 100 plus
    /// its number high.
    pub(crate) fn pdf(pages: usize) -> Vec<u8> {
        let kids = (0..pages)
            .map(|page| format!("{} 0 R", page + 3))
            .collect::<Vec<_>>()
            .join(" ");
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>"),
        ];
        for page in 1..=pages {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 {}] >>",
                100 + page
            ));
        }
        let mut file = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(file.len());
            file.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
        }
        let table = file.len();
        file.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        file.extend_from_slice(b"0000000000 65535 f \n");
        for offset in offsets {
            file.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        file.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        file
    }

    /// Whether poppler is installed here.
    pub(crate) fn poppler_is_installed() -> bool {
        ["pdfinfo", "pdftoppm"].iter().all(|program| {
            std::process::Command::new(program)
                .arg("-v")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok()
        })
    }

    /// Stand-ins for the two programs, for a machine without poppler: a
    /// `pdfinfo` that says the PDF has `total` pages, and a `pdftoppm` that
    /// writes, for page `n` of those asked for, a JPEG `10 + n` pixels wide,
    /// named with two digits as the real one names the pages of a PDF with
    /// fewer than 100. Both write their arguments to `calls.txt` in
    /// `folder`.
    #[cfg(unix)]
    pub(crate) fn stand_ins(folder: &Path, total: u64) -> PdfPrograms {
        use std::os::unix::fs::PermissionsExt as _;
        for page in 1..=total {
            let image =
                image::RgbImage::from_pixel(10 + page as u32, 8, image::Rgb([200, 200, 200]));
            image
                .save_with_format(
                    folder.join(format!("drawn-{page}.jpg")),
                    image::ImageFormat::Jpeg,
                )
                .unwrap();
        }
        let quoted = crate::tools::shell::posix_quote(&folder.display().to_string());
        let write = |name: &str, script: String| {
            let path = folder.join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        PdfPrograms {
            pdfinfo: write(
                "pdfinfo",
                format!(
                    "#!/bin/sh\necho \"pdfinfo $*\" >> {quoted}/calls.txt\necho 'Title:          Stand-in'\necho 'Pages:          {total}'\n"
                ),
            ),
            pdftoppm: write(
                "pdftoppm",
                format!(
                    concat!(
                        "#!/bin/sh\n",
                        "echo \"pdftoppm $*\" >> {folder}/calls.txt\n",
                        "while [ $# -gt 2 ]; do\n",
                        "  case \"$1\" in\n",
                        "    -f) first=$2; shift ;;\n",
                        "    -l) last=$2; shift ;;\n",
                        "  esac\n",
                        "  shift\n",
                        "done\n",
                        "page=$first\n",
                        "while [ \"$page\" -le \"$last\" ]; do\n",
                        "  cp {folder}/drawn-$page.jpg \"$(printf '%s-%02d.jpg' \"$2\" \"$page\")\"\n",
                        "  page=$((page + 1))\n",
                        "done\n",
                    ),
                    folder = quoted
                ),
            ),
        }
    }

    /// The width of a JPEG, which says which page a stand-in drew.
    #[cfg(unix)]
    pub(crate) fn width(image: &[u8]) -> u32 {
        image::ImageReader::new(std::io::Cursor::new(image))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap()
            .0
    }

    #[test]
    fn pages_are_one_page_or_a_range_of_at_most_twenty() {
        for (pages, first, last) in [
            ("3", 3, 3),
            ("1-5", 1, 5),
            ("10-20", 10, 20),
            (" 2 - 4 ", 2, 4),
            ("7-7", 7, 7),
            ("1-20", 1, 20),
            ("101-120", 101, 120),
        ] {
            assert_eq!(
                parse_pages(pages).unwrap(),
                PageRange { first, last },
                "{pages}"
            );
        }
        for pages in [
            "", "0", "0-3", "5-1", "a", "1-", "-5", "1-2-3", "1,3", "1..5", "+2", "2.5", "all",
        ] {
            let error = parse_pages(pages).unwrap_err().to_string();
            assert!(
                error.contains("such as \"3\" or \"1-5\""),
                "{pages}: {error}"
            );
        }
        for pages in ["1-21", "5-100"] {
            let error = parse_pages(pages).unwrap_err().to_string();
            assert!(error.contains("at most 20"), "{pages}: {error}");
        }
        assert_eq!(PageRange { first: 3, last: 7 }.count(), 5);
    }

    #[test]
    fn a_pdf_of_more_than_ten_pages_needs_pages() {
        let path = Path::new("/work/paper.pdf");
        let all = |total| pages_to_read(path, total, None);
        assert_eq!(all(1).unwrap(), PageRange { first: 1, last: 1 });
        assert_eq!(all(10).unwrap(), PageRange { first: 1, last: 10 });
        let error = all(11).unwrap_err().to_string();
        assert!(error.contains("has 11 pages"), "{error}");
        assert!(error.contains("ask for a range with pages"), "{error}");
        assert!(all(0).unwrap_err().to_string().contains("no pages"));

        // The pages asked for are returned as far as the PDF has them.
        let asked = |first, last| pages_to_read(path, 12, Some(PageRange { first, last }));
        assert_eq!(asked(1, 5).unwrap(), PageRange { first: 1, last: 5 });
        assert_eq!(asked(8, 20).unwrap(), PageRange { first: 8, last: 12 });
        assert_eq!(
            asked(12, 12).unwrap(),
            PageRange {
                first: 12,
                last: 12
            }
        );
        let error = asked(13, 14).unwrap_err().to_string();
        assert!(error.contains("has no page 13"), "{error}");
    }

    #[test]
    fn a_pdf_is_known_by_how_it_starts() {
        assert!(is_pdf(b"%PDF-1.7\n%\xe2\xe3"));
        assert!(is_pdf(&pdf(1)));
        assert!(!is_pdf(b"PDF"));
        assert!(!is_pdf(b"\x89PNG"));
        assert!(!is_pdf(b""));
    }

    #[tokio::test]
    async fn a_program_that_is_not_installed_is_named_with_what_to_install() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a.pdf");
        std::fs::write(&file, pdf(1)).unwrap();
        let programs = PdfPrograms {
            pdfinfo: folder.path().join("no-such-pdfinfo"),
            pdftoppm: folder.path().join("no-such-pdftoppm"),
        };
        let cancel = CancellationToken::new();
        let error = programs
            .page_count(&file, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("no-such-pdfinfo was not found"), "{error}");
        assert!(error.contains("install poppler"), "{error}");
        let error = programs
            .draw(&file, PageRange { first: 1, last: 1 }, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("no-such-pdftoppm was not found"), "{error}");
    }

    /// The programs are asked for the pages by their numbers, and the
    /// images come back in the order of the pages.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_programs_are_asked_for_the_pages_and_the_images_come_in_order() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a.pdf");
        std::fs::write(&file, pdf(12)).unwrap();
        let programs = stand_ins(folder.path(), 12);
        let cancel = CancellationToken::new();
        assert_eq!(programs.page_count(&file, &cancel).await.unwrap(), 12);
        let images = programs
            .draw(&file, PageRange { first: 8, last: 11 }, &cancel)
            .await
            .unwrap();
        let widths: Vec<u32> = images.iter().map(|image| width(image)).collect();
        assert_eq!(widths, [18, 19, 20, 21]);
        let calls = std::fs::read_to_string(folder.path().join("calls.txt")).unwrap();
        let calls: Vec<&str> = calls.lines().collect();
        assert_eq!(calls[0], format!("pdfinfo {}", file.display()));
        assert!(
            calls[1].starts_with(&format!(
                "pdftoppm -jpeg -r {PAGE_DPI} -f 8 -l 11 {} ",
                file.display()
            )),
            "{calls:?}"
        );
    }

    /// A program that fails is reported with its own first words, one that
    /// does not say how many pages there are is too, and so is one that
    /// draws fewer pages than asked for.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_that_fails_is_reported_with_its_reason() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a.pdf");
        std::fs::write(&file, b"%PDF-1.4\nbroken").unwrap();
        let script = |name: &str, text: &str| {
            let path = folder.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let cancel = CancellationToken::new();
        let failing = PdfPrograms {
            pdfinfo: script(
                "failing",
                "echo >&2; echo 'Syntax Error: no trailer' >&2; exit 1",
            ),
            pdftoppm: script("drawing-nothing", "exit 0"),
        };
        let error = failing
            .page_count(&file, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.ends_with("failing failed: Syntax Error: no trailer"),
            "{error}"
        );
        let error = failing
            .draw(&file, PageRange { first: 1, last: 2 }, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("drew 0 of the 2 pages"), "{error}");
        let silent = PdfPrograms {
            pdfinfo: script("silent", "echo 'Title: x'"),
            ..failing
        };
        let error = silent
            .page_count(&file, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("did not say how many pages"), "{error}");

        // A cancelled read stops waiting for the program.
        let slow = PdfPrograms {
            pdfinfo: script("slow", "sleep 20"),
            ..silent
        };
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let started = std::time::Instant::now();
        assert!(slow.page_count(&file, &cancelled).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// With poppler itself, where it is installed.
    #[tokio::test]
    async fn poppler_counts_and_draws_the_pages_of_a_pdf() {
        if !poppler_is_installed() {
            eprintln!("poppler is not installed; its programs are checked by stand-ins only");
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("it's a paper.pdf");
        std::fs::write(&file, pdf(12)).unwrap();
        let programs = PdfPrograms::default();
        let cancel = CancellationToken::new();
        assert_eq!(programs.page_count(&file, &cancel).await.unwrap(), 12);
        let images = programs
            .draw(&file, PageRange { first: 9, last: 11 }, &cancel)
            .await
            .unwrap();
        assert_eq!(images.len(), 3);
        // Page n is 100 + n points high: at 100 dots per inch, of which a
        // point is a 72nd, the pages grow by more than a pixel each.
        let heights: Vec<u32> = images
            .iter()
            .map(|image| {
                image::ImageReader::new(std::io::Cursor::new(image))
                    .with_guessed_format()
                    .unwrap()
                    .into_dimensions()
                    .unwrap()
                    .1
            })
            .collect();
        assert!(
            heights[0] < heights[1] && heights[1] < heights[2],
            "{heights:?}"
        );
        assert!((150..=156).contains(&heights[0]), "{heights:?}");

        // What is no PDF is refused with poppler's own reason.
        let broken = folder.path().join("broken.pdf");
        std::fs::write(&broken, b"%PDF-1.4\nnot a pdf at all").unwrap();
        let error = programs
            .page_count(&broken, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("Could not read the PDF"), "{error}");
    }
}
