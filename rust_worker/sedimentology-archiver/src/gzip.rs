use std::fmt::Debug;
use std::io::{BufWriter, LineWriter, Write};

use flate2::write::GzEncoder;

pub trait GzipWriter<W: Write + Debug> {
    fn flush_gzip(&mut self);
    fn into_gzip_encoder(self) -> GzEncoder<W>;
}

impl<W: Write + Debug> GzipWriter<W> for BufWriter<GzEncoder<W>> {
    fn flush_gzip(&mut self) {
        self.flush().unwrap();
    }

    fn into_gzip_encoder(self) -> GzEncoder<W> {
        self.into_inner().unwrap()
    }
}

impl<W: Write + Debug> GzipWriter<W> for LineWriter<GzEncoder<W>> {
    fn flush_gzip(&mut self) {
        self.flush().unwrap();
    }

    fn into_gzip_encoder(self) -> GzEncoder<W> {
        self.into_inner().unwrap()
    }
}

impl<W: Write + Debug> GzipWriter<W> for csv::Writer<GzEncoder<W>> {
    fn flush_gzip(&mut self) {
        self.flush().unwrap();
    }

    fn into_gzip_encoder(self) -> GzEncoder<W> {
        self.into_inner().unwrap()
    }
}

pub fn finish_gzip<W: Write + Debug, B: GzipWriter<W>>(mut writer: B) -> W {
    writer.flush_gzip();
    writer.into_gzip_encoder().finish().unwrap()
}
