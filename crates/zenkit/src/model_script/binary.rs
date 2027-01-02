// Copyright (c) 2026 skejt23 (ZenKit Rust port)
// Copyright (c) 2022-2024 GothicKit Contributors.
// SPDX-License-Identifier: MIT
use super::*;
fn common(r: &mut Reader<'_>, b: &mut Budget) -> Result<Common> {
    Ok(Common {
        name: line(r, b)?,
        layer: r.u32(CTX)?,
        next: line(r, b)?,
        blend_in: r.f32(CTX)?,
        blend_out: r.f32(CTX)?,
        flags: Flags(line(r, b)?),
    })
}
/// Reads a float word that must hold a whole number within `i32` range.
fn whole(r: &mut Reader<'_>) -> Result<i32> {
    let p = r.position();
    let v = r.f32(CTX)?;
    if v.is_finite() && v.fract() == 0.0 && v >= i32::MIN as f32 && v < -(i32::MIN as f32) {
        Ok(v as i32)
    } else {
        Err(at(ErrorKind::InvalidData, p))
    }
}
/// Reads a camera tremor's reach, which is compiled as its square: the root, which must be
/// a whole number whose square is the stored value.
fn reach(r: &mut Reader<'_>) -> Result<i32> {
    let p = r.position();
    let square = r.f32(CTX)?;
    let root = square.sqrt();
    if root.fract() == 0.0 && root * root == square && root < -(i32::MIN as f32) {
        Ok(root as i32)
    } else {
        Err(at(ErrorKind::InvalidData, p))
    }
}
/// What is left of a chunk, as it stands.
fn rest(r: &mut Reader<'_>, b: &mut Budget) -> Result<Vec<u8>> {
    let p = r.position();
    kept(r.take_bytes(r.remaining(), CTX)?, p, b)
}
fn event(id: u16, r: &mut Reader<'_>, b: &mut Budget) -> Result<Event> {
    if matches!(id, 0xf5a6..=0xf5a8 | 0xf5ab..=0xf5ae) {
        let framed = r.remaining() >= 4;
        return Ok(Event::Other(OtherEvent {
            frame: framed.then(|| r.i32(CTX)).transpose()?,
            kind: OtherKind::Chunk(id),
            data: rest(r, b)?,
        }));
    }
    let frame = r.i32(CTX)?;
    Ok(match id {
        0xf5a1 | 0xf5a2 => {
            let s = Sound {
                frame,
                name: line(r, b)?,
                range: r.f32(CTX)?,
                empty_slot: Bool32(r.u32(CTX)?),
            };
            if id == 0xf5a1 {
                Event::Sound(s)
            } else {
                Event::GroundSound(s)
            }
        }
        0xf5a3 => {
            let name = line(r, b)?;
            let start = r.position();
            let mut arguments = vec![];
            while r.remaining() != 0 {
                let p = r.position();
                let v = line(r, b)?;
                push(&mut arguments, v, b, p)?;
            }
            let t = Tag {
                frame,
                name,
                arguments,
                attached: false,
            };
            validate_tag(&t, start)?;
            Event::Tag(t)
        }
        0xf5a4 => Event::Particle(Particle {
            frame,
            index: whole(r)?,
            name: line(r, b)?,
            position: line(r, b)?,
            attached: Bool32(r.u32(CTX)?),
            attachment_literal: None,
        }),
        0xf5a5 => Event::ParticleStop(ParticleStop {
            frame,
            index: whole(r)?,
        }),
        0xf5a9 => Event::Morph(Morph {
            frame,
            animation: line(r, b)?,
            node: line(r, b)?,
            compiled_values: Some([r.f32(CTX)?, r.f32(CTX)?]),
        }),
        0xf5aa => Event::CameraTremor(CameraTremor {
            frame,
            fields: [reach(r)?, whole(r)?, whole(r)?, whole(r)?],
        }),
        _ => return Err(at(ErrorKind::Unsupported, r.position() - 4)),
    })
}
pub(super) fn read(r: &mut Reader<'_>, b: &mut Budget) -> Result<ModelScript> {
    let mut s = ModelScript::default();
    let mut group: Option<(usize, usize, usize)> = None;
    // Compiled events stay on the last ordinary animation across declarations.
    let mut owner = None;
    let mut ended = false;
    let mut model_open = false;
    let mut enum_open = false;
    while r.remaining() != 0 {
        let p = r.position();
        if ended {
            return Err(at(ErrorKind::Unsupported, p));
        }
        let (id, mut c) = chunk(r, b)?;
        if group.is_some() && !matches!(id, 0xf5a1..=0xf5af) {
            return Err(at(ErrorKind::InvalidData, p));
        }
        match id {
            0xf000 => {
                if s.root.is_some() {
                    return Err(at(ErrorKind::InvalidData, p));
                }
                s.root = Some(Root {
                    value: c.u32(CTX)?,
                    path: line(&mut c, b)?,
                });
            }
            0xf100 => {
                if s.source.is_some() {
                    return Err(at(ErrorKind::InvalidData, p));
                }
                s.source = Some(Source {
                    date: Date::read(&mut c, CTX)?,
                    path: line(&mut c, b)?,
                });
            }
            0xf300 => {
                let skeleton = Skeleton {
                    disable_mesh: Bool32(c.u32(CTX)?),
                    name: line(&mut c, b)?,
                };
                if s.skeleton.is_none() {
                    s.skeleton = Some(skeleton);
                } else {
                    let recovery = Recovery::RepeatedSkeleton;
                    push(
                        &mut s.diagnostics,
                        Diagnostic {
                            offset: p,
                            recovery,
                        },
                        b,
                        p,
                    )?;
                }
            }
            0xf400 => {
                let v = line(&mut c, b)?;
                push(&mut s.meshes, v, b, p)?;
            }
            0xf520 => {
                let v = Animation {
                    common: common(&mut c, b)?,
                    model: line(&mut c, b)?,
                    direction: Direction(line(&mut c, b)?),
                    first_frame: c.i32(CTX)?,
                    last_frame: c.i32(CTX)?,
                    fps: c.f32(CTX)?,
                    speed: c.f32(CTX)?,
                    collision_volume_scale: c.f32(CTX)?,
                    events: vec![],
                };
                push(&mut s.animations, v, b, p)?;
                owner = Some(s.animations.len() - 1);
            }
            0xf530 => {
                let v = Alias {
                    common: common(&mut c, b)?,
                    alias: line(&mut c, b)?,
                    direction: Direction(line(&mut c, b)?),
                };
                push(&mut s.aliases, v, b, p)?;
            }
            0xf540 => {
                let v = Blend {
                    name: line(&mut c, b)?,
                    next: line(&mut c, b)?,
                    blend_in: c.f32(CTX)?,
                    blend_out: c.f32(CTX)?,
                    layer: None,
                    flags: None,
                    events: vec![],
                };
                push(&mut s.blends, v, b, p)?;
            }
            0xf570 => {
                let v = Combination {
                    common: common(&mut c, b)?,
                    model: line(&mut c, b)?,
                    last_frame: c.i32(CTX)?,
                    events: vec![],
                };
                push(&mut s.combinations, v, b, p)?;
            }
            0xf580 => {
                let v = line(&mut c, b)?;
                push(&mut s.disabled_animations, v, b, p)?;
            }
            0xf590 => {
                let mut v = ModelTag {
                    frame: Some(c.i32(CTX)?),
                    name: line(&mut c, b)?,
                    bone: line(&mut c, b)?,
                    extra: vec![],
                };
                // Compiled model tags can pad their lines with whitespace.
                // This substream ends at the declared chunk boundary.
                let tail = c.clone().take_bytes(c.remaining(), CTX)?;
                let padding = tail.iter().rev().take_while(|&&byte| space(byte)).count();
                while c.remaining() > padding {
                    let p = c.position();
                    let text = line(&mut c, b)?;
                    if !text.iter().all(|&byte| space(byte)) {
                        push(&mut v.extra, text, b, p)?;
                    }
                }
                c.take_bytes(c.remaining(), CTX)?;
                push(&mut s.model_tags, v, b, p)?;
            }
            0xf5a0 => {
                let index = owner.ok_or_else(|| at(ErrorKind::InvalidData, p))?;
                let count = c.u32(CTX)? as usize;
                let start = s.animations[index].events.len();
                group = Some((index, start, count));
                push(
                    &mut s.markers,
                    Marker {
                        id,
                        offset: p,
                        value: Some(count as u32),
                    },
                    b,
                    p,
                )?;
            }
            0xf5a1..=0xf5ae => {
                let index = owner.ok_or_else(|| at(ErrorKind::InvalidData, p))?;
                let v = event(id, &mut c, b)?;
                push(&mut s.animations[index].events, v, b, p)?;
                if let Some((i, start, count)) = group
                    && s.animations[i].events.len() - start > count
                {
                    return Err(at(ErrorKind::InvalidData, p));
                }
            }
            0xf5af => {
                let (i, start, count) =
                    group.take().ok_or_else(|| at(ErrorKind::InvalidData, p))?;
                if s.animations[i].events.len() - start != count {
                    return Err(at(ErrorKind::InvalidData, p));
                }
                push(
                    &mut s.markers,
                    Marker {
                        id,
                        offset: p,
                        value: None,
                    },
                    b,
                    p,
                )?;
            }
            0xf200 => {
                if model_open {
                    return Err(at(ErrorKind::InvalidData, p));
                }
                model_open = true;
                push(
                    &mut s.markers,
                    Marker {
                        id,
                        offset: p,
                        value: None,
                    },
                    b,
                    p,
                )?;
            }
            0xf500 => {
                if enum_open {
                    return Err(at(ErrorKind::InvalidData, p));
                }
                enum_open = true;
                push(
                    &mut s.markers,
                    Marker {
                        id,
                        offset: p,
                        value: None,
                    },
                    b,
                    p,
                )?;
            }
            0xf5ff => {
                if !enum_open {
                    return Err(at(ErrorKind::InvalidData, p));
                }
                enum_open = false;
                push(
                    &mut s.markers,
                    Marker {
                        id,
                        offset: p,
                        value: None,
                    },
                    b,
                    p,
                )?;
            }
            0xf2ff => {
                if !model_open || enum_open {
                    return Err(at(ErrorKind::InvalidData, p));
                }
                model_open = false;
                push(
                    &mut s.markers,
                    Marker {
                        id,
                        offset: p,
                        value: None,
                    },
                    b,
                    p,
                )?;
            }
            0xffff => {
                if model_open || enum_open {
                    return Err(at(ErrorKind::InvalidData, p));
                }
                ended = true;
                push(
                    &mut s.markers,
                    Marker {
                        id,
                        offset: p,
                        value: None,
                    },
                    b,
                    p,
                )?;
            }
            ..0xf000 => return Err(at(ErrorKind::Unsupported, p)),
            _ => {
                let v = OtherChunk {
                    id,
                    offset: p,
                    data: rest(&mut c, b)?,
                };
                push(&mut s.other_chunks, v, b, p)?;
            }
        }
        finish(&c)?;
    }
    if group.is_some() || model_open || enum_open || !ended {
        return Err(at(ErrorKind::InvalidData, r.position()));
    }
    Ok(s)
}
