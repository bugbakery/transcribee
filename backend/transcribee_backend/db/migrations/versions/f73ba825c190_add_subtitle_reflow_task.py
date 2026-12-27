"""add subtitle reflow task

Revision ID: f73ba825c190
Revises: c9d4c04a9125
Create Date: 2026-12-27 01:43:33.477802

"""
from alembic import op
import sqlalchemy as sa
import sqlmodel


# revision identifiers, used by Alembic.
revision = 'f73ba825c190'
down_revision = 'c9d4c04a9125'
branch_labels = None
depends_on = None

tasktype = sa.Enum(
    "IDENTIFY_SPEAKERS",
    "TRANSCRIBE",
    "REENCODE",
    "EXPORT",
    "SUBTITLE_REFLOW",
    name="tasktype",
)

def upgrade() -> None:
    with op.get_context().autocommit_block():
        op.execute("ALTER TYPE tasktype ADD VALUE 'SUBTITLE_REFLOW'")


def downgrade() -> None:
    op.execute(task.delete().where(task.c.task_type == op.inline_literal("SUBTITLE_REFLOW")))

    tasktype_new = sa.Enum(
        "IDENTIFY_SPEAKERS",
        "TRANSCRIBE",
        "REENCODE",
        "EXPORT",
        name="tasktype_new",
    )
    task = table("task", sa.column("task_type", tasktype))

    with op.batch_alter_table("task", schema=None) as batch_op:
        batch_op.alter_column(
            "task_type",
            existing_type=tasktype,
            type_=tasktype_new,
            existing_nullable=False,
            postgresql_using="task_type::tasktype_new",
        )

    tasktype.drop(op.get_bind())

    op.execute("ALTER TYPE tasktype_new RENAME TO task_type")
