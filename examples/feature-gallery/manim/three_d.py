"""A Manim Community ThreeDScene for the AniMathIO importer."""

from manim import DEGREES, ThreeDAxes, ThreeDScene, Create, Surface, Text, UP, Write


class Gallery3D(ThreeDScene):
    def construct(self):
        title = Text("3D scene import", font_size=56)
        title.shift(3.2 * UP)
        # z stops at 2 so the +z arrow stays below the title band in the
        # imported project (the axes are their own full-canvas clip there).
        axes = ThreeDAxes(x_range=[-4, 4, 1], y_range=[-4, 4, 1], z_range=[-3, 2, 1])
        saddle = Surface(
            lambda u, v: (u, v, (u * u - v * v) / 5),
            u_range=[-2.5, 2.5],
            v_range=[-2.5, 2.5],
        )
        self.set_camera_orientation(phi=68 * DEGREES, theta=-60 * DEGREES)
        self.play(Write(title))
        self.add(axes)
        self.play(Create(saddle), run_time=2)
        self.begin_ambient_camera_rotation(rate=0.25)
        self.wait(3)
