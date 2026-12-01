//! Systems without camera capture: no camera.

use std::time::Duration;

use crate::{CameraInfo, Error, Frame, Request};

pub(crate) fn list() -> Vec<CameraInfo> {
    Vec::new()
}

pub(crate) struct Camera;

impl Camera {
    pub fn open(_camera: &CameraInfo, _req: Request) -> Result<Camera, Error> {
        Err(Error::NotFound)
    }

    pub fn mode(&self) -> (u32, u32, u32) {
        (0, 0, 0)
    }

    pub fn next_frame(&mut self, _timeout: Duration) -> Result<Option<Frame>, Error> {
        Err(Error::NotFound)
    }
}
